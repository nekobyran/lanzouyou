// RED draft: include as a cfg(test) module once the shared source freeze opens.
// `testOrigin` and `testNowMs` are test-only seams, never production inputs.
use crate::parser_dispatch_json;
use serde_json::{json, Value};
use std::{
    io::{Read, Write},
    net::TcpListener,
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};

fn dispatch(command: Value) -> Value {
    serde_json::from_str(&parser_dispatch_json(
        &json!({"op":"github_account", "command":command}).to_string(),
    ))
    .unwrap()
}

// A real loopback HTTP server; all credentials below are inert fixture values.
fn fixture(replies: Vec<&'static str>) -> (String, JoinHandle<Vec<String>>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    listener.set_nonblocking(true).unwrap();
    let origin = format!("http://{}", listener.local_addr().unwrap());
    let handle = thread::spawn(move || {
        let mut requests = Vec::new();
        let deadline = Instant::now() + Duration::from_secs(4);
        for reply in replies {
            let mut stream = loop {
                match listener.accept() {
                    Ok((stream, _)) => break stream,
                    Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                        if Instant::now() >= deadline {
                            return requests;
                        }
                        thread::sleep(Duration::from_millis(10));
                    }
                    Err(error) => panic!("fixture accept failed: {error}"),
                }
            };
            stream
                .set_read_timeout(Some(Duration::from_secs(2)))
                .unwrap();
            let mut bytes = Vec::new();
            let mut buffer = [0u8; 4096];
            let header_end = loop {
                let count = stream.read(&mut buffer).unwrap();
                assert!(count > 0);
                bytes.extend_from_slice(&buffer[..count]);
                if let Some(index) = bytes.windows(4).position(|part| part == b"\r\n\r\n") {
                    break index + 4;
                }
            };
            let headers = String::from_utf8_lossy(&bytes[..header_end]);
            let length = headers
                .lines()
                .find_map(|line| {
                    let (key, value) = line.split_once(':')?;
                    key.eq_ignore_ascii_case("content-length")
                        .then(|| value.trim().parse::<usize>().unwrap())
                })
                .unwrap_or(0);
            while bytes.len() < header_end + length {
                let count = stream.read(&mut buffer).unwrap();
                assert!(count > 0);
                bytes.extend_from_slice(&buffer[..count]);
            }
            requests.push(String::from_utf8(bytes).unwrap());
            write!(stream, "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}", reply.len(), reply).unwrap();
        }
        requests
    });
    (origin, handle)
}

const DEVICE: &str = r#"{"device_code":"fixture-device","user_code":"CODE-TEST","verification_uri":"https://github.com/login/device","expires_in":60,"interval":5}"#;
const GRANT: &str = r#"{"access_token":"fixture-access","token_type":"bearer","refresh_token":"fixture-refresh","expires_in":3600,"refresh_token_expires_in":7200}"#;

fn begin(origin: &str) -> Value {
    dispatch(
        json!({"action":"begin","clientId":"fixture-client","testOrigin":origin,"testNowMs":0}),
    )
}
fn poll(flow: &str, now: u64) -> Value {
    dispatch(json!({"action":"poll","flowId":flow,"testNowMs":now}))
}

#[test]
fn test_github_account_device_pending_slow_down_and_verified_profile() {
    let (origin, server) = fixture(vec![
        DEVICE,
        r#"{"error":"authorization_pending"}"#,
        r#"{"error":"slow_down"}"#,
        GRANT,
        r#"{"login":"fixture-user","avatar_url":"https://example.test/avatar","html_url":"https://github.com/fixture-user"}"#,
    ]);
    let started = begin(&origin);
    assert_eq!(started["ok"], true);
    assert_eq!(started["data"]["userCode"], "CODE-TEST");
    assert_eq!(
        started["data"]["verificationUri"],
        "https://github.com/login/device"
    );
    let flow = started["data"]["flowId"].as_str().unwrap();
    let pending = poll(flow, 5000);
    assert_eq!(pending["data"]["status"], "pending");
    assert!(pending["data"].get("session").is_none());
    let slow = poll(flow, 10000);
    assert_eq!(slow["data"]["status"], "pending");
    assert_eq!(slow["data"]["intervalSeconds"], 10);
    let too_early = poll(flow, 15000);
    assert_eq!(too_early["data"]["status"], "pending");
    let done = poll(flow, 20000);
    assert_eq!(done["ok"], true);
    assert_eq!(done["data"]["status"], "authorized");
    assert_eq!(done["data"]["profile"]["login"], "fixture-user");
    assert_eq!(done["data"]["session"]["accessToken"], "fixture-access");
    let requests = server.join().unwrap();
    assert_eq!(requests.len(), 5);
    assert!(requests[0].starts_with("POST /login/device/code "));
    assert!(requests[0].contains("client_id=fixture-client"));
    assert!(requests[0].contains("scope=public_repo"));
    for request in &requests[1..4] {
        assert!(request.starts_with("POST /login/oauth/access_token "));
        assert!(request.contains("device_code=fixture-device"));
        assert!(
            request.contains("grant_type=urn%3Aietf%3Aparams%3Aoauth%3Agrant-type%3Adevice_code")
        );
    }
    assert!(requests[4].starts_with("GET /user "));
    assert!(requests[4]
        .to_ascii_lowercase()
        .contains("authorization: bearer fixture-access"));
}

#[test]
fn test_github_account_invalid_challenge_never_produces_session() {
    let (origin, server) = fixture(vec![
        r#"{"device_code":"fixture-device","user_code":"CODE","verification_uri":"https://invalid.test/","expires_in":60,"interval":5}"#,
    ]);
    let result = begin(&origin);
    assert_eq!(result["ok"], false);
    assert!(result["data"].is_null());
    assert_eq!(server.join().unwrap().len(), 1);
}

#[test]
fn test_github_account_cancel_and_expiry_do_not_poll_or_return_session() {
    for cancel in [true, false] {
        let (origin, server) = fixture(vec![DEVICE]);
        let started = begin(&origin);
        assert_eq!(started["ok"], true);
        let flow = started["data"]["flowId"].as_str().unwrap();
        if cancel {
            assert_eq!(
                dispatch(json!({"action":"cancel","flowId":flow}))["ok"],
                true
            );
        }
        let result = poll(flow, 60000);
        assert_eq!(result["ok"], false);
        assert!(result["data"].is_null());
        assert_eq!(server.join().unwrap().len(), 1);
    }
}

#[test]
fn test_github_account_denied_and_refresh_identity_mismatch_return_no_session() {
    let (origin, server) = fixture(vec![DEVICE, r#"{"error":"access_denied"}"#]);
    let started = begin(&origin);
    assert_eq!(started["ok"], true);
    let result = poll(started["data"]["flowId"].as_str().unwrap(), 5000);
    assert_eq!(result["ok"], false);
    assert!(result["data"].is_null());
    assert_eq!(server.join().unwrap().len(), 2);

    let (origin, server) = fixture(vec![GRANT, r#"{"login":"different-user"}"#]);
    let result = dispatch(json!({"action":"refresh","clientId":"fixture-client",
        "expectedLogin":"original-user","refreshToken":"fixture-old-refresh","testOrigin":origin}));
    assert_eq!(result["ok"], false);
    assert!(result["data"].is_null());
    let requests = server.join().unwrap();
    assert_eq!(requests.len(), 2);
    assert!(requests[0].starts_with("POST /login/oauth/access_token "));
    assert!(requests[0].contains("grant_type=refresh_token"));
    assert!(requests[1].starts_with("GET /user "));
}
