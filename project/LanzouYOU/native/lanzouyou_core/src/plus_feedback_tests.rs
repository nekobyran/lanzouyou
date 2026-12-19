// JSON ABI regression; the loopback origin is a test-only transport seam.
use crate::parser_dispatch_json;
use serde_json::{json, Value};
use std::{
    io::{Read, Write},
    net::TcpListener,
    thread,
    time::{Duration, Instant},
};

fn dispatch(request: Value) -> Value {
    serde_json::from_str(&parser_dispatch_json(&request.to_string())).unwrap()
}

#[test]
fn test_plus_feedback_device_identity_persists() {
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path().to_str().unwrap();
    let request = json!({"op":"feedback","command":{"action":"identity","storageRoot":root}});
    let first = dispatch(request.clone());
    let second = dispatch(request);
    assert_eq!(first["ok"], true);
    let device = first["data"]["deviceCode"].as_str().unwrap();
    let parts: Vec<_> = device.split('-').collect();
    assert_eq!(
        parts.iter().map(|part| part.len()).collect::<Vec<_>>(),
        [8, 4, 4, 4, 12]
    );
    assert!(parts
        .iter()
        .all(|part| part.bytes().all(|byte| byte.is_ascii_hexdigit())));
    assert_eq!(second["data"]["deviceCode"], device);
}

#[test]
fn test_plus_feedback_anonymous_submit_and_pending_history() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    listener.set_nonblocking(true).unwrap();
    let origin = format!("http://{}", listener.local_addr().unwrap());
    let worker = thread::spawn(move || {
        let mut requests = Vec::new();
        let deadline = Instant::now() + Duration::from_secs(3);
        while requests.len() < 2 && Instant::now() < deadline {
            let (mut stream, _) = match listener.accept() {
                Ok(value) => value,
                Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                    thread::sleep(Duration::from_millis(10));
                    continue;
                }
                Err(error) => panic!("fixture accept failed: {error}"),
            };
            stream
                .set_read_timeout(Some(Duration::from_secs(2)))
                .unwrap();
            let mut bytes = Vec::new();
            let mut buffer = [0; 4096];
            let header_end = loop {
                let count = stream.read(&mut buffer).unwrap();
                assert_ne!(count, 0);
                bytes.extend_from_slice(&buffer[..count]);
                if let Some(index) = bytes.windows(4).position(|part| part == b"\r\n\r\n") {
                    break index + 4;
                }
            };
            let headers = String::from_utf8_lossy(&bytes[..header_end]);
            let content_length = headers
                .lines()
                .find_map(|line| {
                    let (key, value) = line.split_once(':')?;
                    key.eq_ignore_ascii_case("content-length")
                        .then(|| value.trim().parse::<usize>().unwrap())
                })
                .unwrap_or(0);
            while bytes.len() < header_end + content_length {
                let count = stream.read(&mut buffer).unwrap();
                assert_ne!(count, 0);
                bytes.extend_from_slice(&buffer[..count]);
            }
            requests.push(String::from_utf8(bytes).unwrap());
            let (status, body) = if requests.len() == 1 {
                (
                    "201 Created",
                    r#"{"id":"fixture-id","status":"new","createdAt":"2026-11-04T00:00:00Z","content":"fixture"}"#,
                )
            } else {
                (
                    "200 OK",
                    r#"{"schema":1,"version":1,"updatedAt":"2026-11-04T00:00:00Z","entries":[]}"#,
                )
            };
            write!(stream, "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len()).unwrap();
        }
        requests
    });
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path().to_str().unwrap();
    let identity =
        dispatch(json!({"op":"feedback","command":{"action":"identity","storageRoot":root}}));
    let device = identity["data"]["deviceCode"]
        .as_str()
        .unwrap_or("")
        .to_owned();
    let submitted = dispatch(
        json!({"op":"feedback","command":{"action":"submit","storageRoot":root,"content":"fixture","testOrigin":origin}}),
    );
    let history = dispatch(
        json!({"op":"feedback","command":{"action":"history","storageRoot":root,"testOrigin":origin}}),
    );
    let requests = worker.join().unwrap();
    assert_eq!(submitted["ok"], true);
    assert_eq!(history["ok"], true);
    assert_eq!(history["data"]["entries"][0]["id"], "fixture-id");
    assert_eq!(requests.len(), 2);
    assert!(requests[0].starts_with("POST /api/v1/feedback "));
    let body = requests[0].split_once("\r\n\r\n").unwrap().1;
    let body: Value = serde_json::from_str(body).unwrap();
    assert_eq!(body, json!({"content":"fixture","deviceCode":device}));
    assert!(requests[1].starts_with("GET /feedback.json"));
}

// Append to src/plus_feedback_tests.rs after the Rust test window opens.
// The bearer value below is synthetic; no real account or network is used.
fn github_fixture(status: &str, body: &str) -> (String, std::thread::JoinHandle<String>) {
    use std::{
        io::{Read, Write},
        net::TcpListener,
        time::Duration,
    };
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    listener.set_nonblocking(true).unwrap();
    let origin = format!("http://{}", listener.local_addr().unwrap());
    let status = status.to_owned();
    let body = body.to_owned();
    let worker = std::thread::spawn(move || {
        let deadline = std::time::Instant::now() + Duration::from_secs(3);
        let (mut stream, _) = loop {
            match listener.accept() {
                Ok(pair) => break pair,
                Err(error)
                    if error.kind() == std::io::ErrorKind::WouldBlock
                        && std::time::Instant::now() < deadline =>
                {
                    std::thread::sleep(Duration::from_millis(10))
                }
                Err(error) => panic!("fixture accept failed: {error}"),
            }
        };
        stream
            .set_read_timeout(Some(Duration::from_secs(2)))
            .unwrap();
        let mut bytes = Vec::new();
        let mut buffer = [0; 4096];
        while !bytes.windows(4).any(|part| part == b"\r\n\r\n") {
            let count = stream.read(&mut buffer).unwrap();
            assert_ne!(count, 0);
            bytes.extend_from_slice(&buffer[..count]);
        }
        let headers = String::from_utf8(bytes)
            .unwrap()
            .split("\r\n\r\n")
            .next()
            .unwrap()
            .to_owned();
        write!(stream,"HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",body.len()).unwrap();
        headers
    });
    (origin, worker)
}

#[test]
fn test_plus_feedback_github_missing_session_does_not_send() {
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path().to_str().unwrap();
    let response = dispatch(json!({"op":"feedback","command":{"action":"submit",
        "storageRoot":root,"identity":"github","content":"fixture"}}));
    assert_eq!(response["error"]["code"], "github_login_required");
}

#[test]
fn test_plus_feedback_github_session_is_one_request_not_stored() {
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path().to_str().unwrap();
    let (origin, worker) = github_fixture(
        "201 Created",
        r#"{"id":"fixture-id","status":"new","createdAt":"2026-11-04T00:00:00Z","content":"fixture"}"#,
    );
    let response = dispatch(json!({"op":"feedback","command":{"action":"submit",
        "storageRoot":root,"identity":"github","githubSession":{"login":"fixture-user","bearer":"synthetic-bearer"},
        "content":"fixture","testOrigin":origin}}));
    let headers = worker.join().unwrap();
    assert_eq!(response["ok"], true);
    assert!(headers
        .lines()
        .any(|line| line.eq_ignore_ascii_case("authorization: Bearer synthetic-bearer")));
    let state = std::fs::read_to_string(directory.path().join("feedback.json")).unwrap();
    assert!(!state.contains("synthetic-bearer"));
    assert!(!response.to_string().contains("synthetic-bearer"));
}

#[test]
fn test_plus_feedback_github_401_no_anonymous_retry() {
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path().to_str().unwrap();
    let (origin, worker) = github_fixture(
        "401 Unauthorized",
        r#"{"error":{"code":"github_identity_invalid"}}"#,
    );
    let response = dispatch(json!({"op":"feedback","command":{"action":"submit",
        "storageRoot":root,"identity":"github","githubSession":{"login":"fixture-user","bearer":"synthetic-bearer"},
        "content":"fixture","testOrigin":origin}}));
    let headers = worker.join().unwrap();
    assert!(headers
        .lines()
        .any(|line| line.eq_ignore_ascii_case("authorization: Bearer synthetic-bearer")));
    assert_eq!(response["error"]["code"], "github_identity_invalid");
}
