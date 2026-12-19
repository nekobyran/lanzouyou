//! GitHub market project discovery JSON contract using local HTTP fixtures.
use serde_json::{json, Value};
use std::{
    io::{Read, Write},
    net::TcpListener,
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};

fn dispatch(command: Value) -> Value {
    serde_json::from_str(&crate::parser_dispatch_json(
        &json!({"op":"lzp_market_projects","command":command}).to_string(),
    ))
    .unwrap()
}
fn github() -> Value {
    json!({"login":"fixture-user","bearer":"fixture-access"})
}
fn repo(owner: &str, name: &str, id: u64, private: bool) -> Value {
    json!({"id":id,"name":name,"private":private,"owner":{"login":owner},
       "html_url":format!("https://github.com/{owner}/{name}"),"default_branch":"main"})
}
fn assert_no_credential(path: &std::path::Path) {
    for entry in std::fs::read_dir(path).unwrap() {
        let path = entry.unwrap().path();
        if path.is_dir() {
            assert_no_credential(&path);
        } else {
            assert!(
                !String::from_utf8_lossy(&std::fs::read(path).unwrap()).contains("fixture-access")
            );
        }
    }
}

#[test]
fn test_github_market_discover_imports_and_preserves_local_edits() {
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path().to_str().unwrap();
    let repo_row = repo("fixture-user", "lzpmarket-demo", 11, false);
    let metadata = json!({"schema":1,"name":"lzpmarket-demo","version":"1.0.0",
        "versionMode":"semantic","sources":"sources.lzp","readme":"README.md"});
    let sources = br#"{"version":2,"sources":[{"v":2,"id":"https://www.lanzoux.com/bfixture","kind":0,"title":"fixture","url":"https://www.lanzoux.com/bfixture"}]}"#;
    let sealed = crate::lzpmarket_protocol::encode(sources).unwrap();
    let records = || {
        vec![
            (
                "200 OK",
                serde_json::to_vec(&json!([repo_row.clone()])).unwrap(),
            ),
            ("200 OK", serde_json::to_vec(&metadata).unwrap()),
            ("200 OK", sealed.clone()),
            ("200 OK", b"# Remote README\n".to_vec()),
        ]
    };
    let (origin, server) = fixture_bytes(records().into_iter().chain(records()).collect());
    let command = || {
        json!({"action":"github_discover","storageRoot":root,"force":true,
        "githubSession":github(),"testOrigin":origin})
    };
    let first = dispatch(command());
    assert_eq!(first["ok"], true, "{first}");
    assert_eq!(
        (
            first["data"]["found"].as_u64(),
            first["data"]["added"].as_u64(),
            first["data"]["kept"].as_u64(),
            first["data"]["failed"].as_u64()
        ),
        (Some(1), Some(1), Some(0), Some(0))
    );
    let listed = dispatch(json!({"action":"list","storageRoot":root}));
    let id = listed["data"]["projects"][0]["id"].as_str().unwrap();
    let mut document =
        dispatch(json!({"action":"load","storageRoot":root,"id":id}))["data"].clone();
    assert_eq!(document["readme"], "# Remote README\n");
    assert_eq!(
        serde_json::from_str::<Value>(document["sourcesJson"].as_str().unwrap()).unwrap()
            ["version"],
        2
    );
    document["readme"] = json!("# Local edit\n");
    assert_eq!(
        dispatch(json!({"action":"save","storageRoot":root,"id":id,"document":document}))["ok"],
        true
    );
    let second = dispatch(command());
    assert_eq!(second["ok"], true, "{second}");
    assert_eq!(
        (
            second["data"]["added"].as_u64(),
            second["data"]["kept"].as_u64()
        ),
        (Some(0), Some(1))
    );
    assert_eq!(
        dispatch(json!({"action":"load","storageRoot":root,"id":id}))["data"]["readme"],
        "# Local edit\n"
    );
    let binding = dispatch(
        json!({"action":"github_binding","storageRoot":root,"id":id,"login":"fixture-user"}),
    );
    assert_eq!(binding["data"]["repositoryId"], 11);
    assert_no_credential(directory.path());
    let requests = server.join().unwrap();
    assert_eq!(requests.len(), 8);
    assert!(requests[1].starts_with("GET /raw/fixture-user/lzpmarket-demo/HEAD/lzpmarket.json "));
    assert!(requests[2].starts_with("GET /raw/fixture-user/lzpmarket-demo/HEAD/sources.lzp "));
    assert!(requests[3].starts_with("GET /raw/fixture-user/lzpmarket-demo/HEAD/README.md "));
}

fn fixture_bytes(responses: Vec<(&'static str, Vec<u8>)>) -> (String, JoinHandle<Vec<String>>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    listener.set_nonblocking(true).unwrap();
    let origin = format!("http://{}", listener.local_addr().unwrap());
    let handle = thread::spawn(move || {
        let mut requests = Vec::new();
        let deadline = Instant::now() + Duration::from_secs(10);
        for (status, body) in responses {
            let mut stream = loop {
                match listener.accept() {
                    Ok((stream, _)) => break stream,
                    Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                        if Instant::now() >= deadline {
                            return requests;
                        }
                        thread::sleep(Duration::from_millis(10));
                    }
                    Err(error) => panic!("fixture error: {error}"),
                }
            };
            stream.set_nonblocking(false).unwrap();
            stream
                .set_read_timeout(Some(Duration::from_secs(2)))
                .unwrap();
            let mut request = Vec::new();
            let mut buffer = [0; 4096];
            loop {
                let count = stream.read(&mut buffer).unwrap();
                assert!(count > 0);
                request.extend_from_slice(&buffer[..count]);
                if request.windows(4).any(|part| part == b"\r\n\r\n") {
                    break;
                }
            }
            let end = request
                .windows(4)
                .position(|part| part == b"\r\n\r\n")
                .unwrap()
                + 4;
            let headers = String::from_utf8_lossy(&request[..end]);
            let length = headers
                .lines()
                .find_map(|line| {
                    let (key, value) = line.split_once(':')?;
                    key.eq_ignore_ascii_case("content-length")
                        .then(|| value.trim().parse::<usize>().unwrap())
                })
                .unwrap_or(0);
            while request.len() < end + length {
                let count = stream.read(&mut buffer).unwrap();
                assert!(count > 0);
                request.extend_from_slice(&buffer[..count]);
            }
            requests.push(String::from_utf8(request).unwrap());
            write!(
                stream,
                "HTTP/1.1 {status}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                body.len()
            )
            .unwrap();
            stream.write_all(&body).unwrap();
        }
        requests
    });
    (origin, handle)
}

fn fixture(responses: Vec<(&'static str, Value)>) -> (String, JoinHandle<Vec<String>>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    listener.set_nonblocking(true).unwrap();
    let origin = format!("http://{}", listener.local_addr().unwrap());
    let handle = thread::spawn(move || {
        let mut requests = Vec::new();
        let deadline = Instant::now() + Duration::from_secs(5);
        for (status, body) in responses {
            let mut stream = loop {
                match listener.accept() {
                    Ok((stream, _)) => break stream,
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                        if Instant::now() >= deadline {
                            return requests;
                        }
                        thread::sleep(Duration::from_millis(10));
                    }
                    Err(e) => panic!("fixture error: {e}"),
                }
            };
            stream
                .set_read_timeout(Some(Duration::from_secs(2)))
                .unwrap();
            let mut bytes = Vec::new();
            let mut buf = [0; 4096];
            let end = loop {
                let count = stream.read(&mut buf).unwrap();
                assert!(count > 0);
                bytes.extend_from_slice(&buf[..count]);
                if let Some(index) = bytes.windows(4).position(|v| v == b"\r\n\r\n") {
                    break index + 4;
                }
            };
            let headers = String::from_utf8_lossy(&bytes[..end]);
            let length = headers
                .lines()
                .find_map(|line| {
                    let (name, value) = line.split_once(':')?;
                    name.eq_ignore_ascii_case("content-length")
                        .then(|| value.trim().parse::<usize>().unwrap())
                })
                .unwrap_or(0);
            while bytes.len() < end + length {
                let count = stream.read(&mut buf).unwrap();
                assert!(count > 0);
                bytes.extend_from_slice(&buf[..count]);
            }
            requests.push(String::from_utf8(bytes).unwrap());
            let body = body.to_string();
            write!(stream, "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len()).unwrap();
        }
        requests
    });
    (origin, handle)
}

fn body(request: &str) -> Value {
    serde_json::from_str(request.split_once("\r\n\r\n").unwrap().1).unwrap()
}

fn save_project(root: &str) {
    let doc = json!({"schema":1,"id":"demo","name":"lzpmarket-demo",
      "metadata":{"schema":1,"name":"lzpmarket-demo","version":"1.0.0","versionMode":"semantic","publisher":"fixture-user"},
      "sourcesJson":r#"{"version":2,"sources":[{"v":2,"id":"https://www.lanzoux.com/s/demo","kind":0,"title":"工具","url":"https://www.lanzoux.com/s/demo"}]}"#,
      "readme":"# Demo\n","assets":[{"path":"assets/icon.png","bytesBase64":"iVBORw0KGgoAAAANSUhEUgAAAAIAAAACCAYAAABytg0kAAAAEUlEQVR42mM4oWHzH4QZYAwATKwIrSYdGJMAAAAASUVORK5CYII="}]});
    assert_eq!(
        dispatch(json!({"action":"save","storageRoot":root,"id":"demo","document":doc}))["ok"],
        true
    );
}
fn associate(root: &str, origin: &str) -> Value {
    dispatch(
        json!({"action":"github_associate","storageRoot":root,"id":"demo","repository":"lzpmarket-demo","githubSession":github(),"testOrigin":origin}),
    )
}

#[test]
fn test_github_market_creates_new_repository_then_publishes() {
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path().to_str().unwrap();
    save_project(root);
    let (origin, server) = fixture(vec![
        ("404 Not Found", json!({"message":"Not Found"})),
        (
            "201 Created",
            repo("fixture-user", "lzpmarket-demo", 11, false),
        ),
        ("200 OK", repo("fixture-user", "lzpmarket-demo", 11, false)),
        ("200 OK", json!({"object":{"sha":"head-id"}})),
        ("200 OK", json!({"tree":{"sha":"tree-id"}})),
        ("200 OK", json!({"truncated":false,"tree":[]})),
        ("201 Created", json!({"sha":"blob-1"})),
        ("201 Created", json!({"sha":"blob-2"})),
        ("201 Created", json!({"sha":"blob-3"})),
        ("201 Created", json!({"sha":"blob-4"})),
        ("201 Created", json!({"sha":"new-tree"})),
        ("201 Created", json!({"sha":"new-commit"})),
        ("200 OK", json!({"object":{"sha":"head-id"}})),
        ("200 OK", json!({"object":{"sha":"new-commit"}})),
    ]);
    let response = dispatch(
        json!({"action":"github_publish","storageRoot":root,"id":"demo",
        "githubSession":github(),"testOrigin":origin}),
    );
    assert_eq!(response["ok"], true, "{response}");
    assert_eq!(response["data"]["status"], "published");
    assert_eq!(response["data"]["created"], true);
    let requests = server.join().unwrap();
    assert_eq!(requests.len(), 14);
    assert!(requests[0].starts_with("GET /repos/fixture-user/lzpmarket-demo "));
    assert!(requests[1].starts_with("POST /user/repos "));
    assert_eq!(body(&requests[1])["name"], "lzpmarket-demo");
    assert_eq!(body(&requests[1])["private"], false);
    assert_eq!(body(&requests[1])["auto_init"], true);
    assert_eq!(body(&requests[13])["force"], false);
    assert_no_credential(directory.path());
}

#[test]
fn test_github_market_discovery_paginates_and_filters() {
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path().to_str().unwrap();
    let first: Vec<_> = (1..=100)
        .map(|id| repo("other-user", &format!("lzpmarket-{id}"), id, false))
        .collect();
    let metadata =
        json!({"schema":1,"name":"lzpmarket-last","version":"1.0.0","versionMode":"semantic"});
    let sources = br#"{"version":2,"sources":[{"v":2,"id":"https://www.lanzoux.com/bfixture","kind":0,"title":"fixture","url":"https://www.lanzoux.com/bfixture"}]}"#;
    let (origin, server) = fixture_bytes(vec![
        ("200 OK", serde_json::to_vec(&first).unwrap()),
        (
            "200 OK",
            serde_json::to_vec(&json!([
                repo("fixture-user", "lzpmarket-last", 101, false),
                repo("fixture-user", "lzpmarket-private", 102, true),
                repo("fixture-user", "ordinary", 103, false)
            ]))
            .unwrap(),
        ),
        ("200 OK", serde_json::to_vec(&metadata).unwrap()),
        (
            "200 OK",
            crate::lzpmarket_protocol::encode(sources).unwrap(),
        ),
        ("200 OK", b"# Remote README\n".to_vec()),
    ]);
    let response = dispatch(json!({"action":"github_discover","storageRoot":root,
        "githubSession":github(),"testOrigin":origin}));
    assert_eq!(response["ok"], true, "{response}");
    assert_eq!(response["data"]["found"], 1);
    assert_eq!(response["data"]["added"], 1);
    let requests = server.join().unwrap();
    assert_eq!(requests.len(), 5);
    assert!(requests[1]
        .starts_with("GET /user/repos?affiliation=owner&visibility=public&per_page=100&page=2 "));
}

fn json_reply(status: &'static str, value: Value) -> (&'static str, Vec<u8>) {
    (status, serde_json::to_vec(&value).unwrap())
}
fn valid_existing_repository_replies() -> Vec<(&'static str, Vec<u8>)> {
    let sources = br#"{"version":2,"sources":[{"v":2,"id":"https://www.lanzoux.com/bfixture","kind":0,"title":"fixture","url":"https://www.lanzoux.com/bfixture"}]}"#;
    vec![
        json_reply("200 OK", repo("fixture-user", "lzpmarket-demo", 11, false)),
        json_reply(
            "200 OK",
            json!({"schema":1,"name":"lzpmarket-demo","version":"1.0.0","versionMode":"semantic"}),
        ),
        (
            "200 OK",
            crate::lzpmarket_protocol::encode(sources).unwrap(),
        ),
        ("200 OK", b"# Remote README\n".to_vec()),
    ]
}
#[test]
fn test_github_market_association_validates_content_and_branch_conflict_stops_publish() {
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path().to_str().unwrap();
    save_project(root);
    let mismatch = dispatch(
        json!({"action":"github_associate","storageRoot":root,"id":"demo",
        "repository":"lzpmarket-other","githubSession":github(),"testOrigin":"http://127.0.0.1:1"}),
    );
    assert_eq!(mismatch["ok"], false);
    assert_eq!(mismatch["error"]["code"], "invalid_argument");
    assert!(mismatch["error"]["message"]
        .as_str()
        .unwrap()
        .contains("不一致"));
    let mut replies = valid_existing_repository_replies();
    replies.extend([
        json_reply("200 OK", repo("fixture-user", "lzpmarket-demo", 11, false)),
        json_reply("200 OK", json!({"object":{"sha":"head-id"}})),
        json_reply("200 OK", json!({"tree":{"sha":"tree-id"}})),
        json_reply("200 OK", json!({"truncated":false,"tree":[]})),
        json_reply("201 Created", json!({"sha":"blob-1"})),
        json_reply("201 Created", json!({"sha":"blob-2"})),
        json_reply("201 Created", json!({"sha":"blob-3"})),
        json_reply("201 Created", json!({"sha":"blob-4"})),
        json_reply("201 Created", json!({"sha":"new-tree"})),
        json_reply("201 Created", json!({"sha":"new-commit"})),
        json_reply("200 OK", json!({"object":{"sha":"other-head"}})),
    ]);
    let (origin, server) = fixture_bytes(replies);
    assert_eq!(associate(root, &origin)["ok"], true);
    let after = dispatch(json!({"action":"load","storageRoot":root,"id":"demo"}));
    assert_eq!(after["data"]["readme"], "# Demo\n");
    let response = dispatch(
        json!({"action":"github_publish","storageRoot":root,"id":"demo","githubSession":github(),"testOrigin":origin}),
    );
    assert_eq!(response["ok"], false);
    let requests = server.join().unwrap();
    assert_eq!(requests.len(), 15);
    assert!(!requests.iter().any(|request| request.starts_with("PATCH ")));
    assert_no_credential(directory.path());
}
#[test]
fn test_github_market_association_does_not_adopt_unmanaged_path() {
    let cases = [
        (
            "unmanaged blob at file path",
            json!([{"path":"assets/icon.png","type":"blob","sha":"unmanaged-id"}]),
        ),
        (
            "unmanaged tree at file path",
            json!([
            {"path":"assets/icon.png","type":"tree","sha":"unmanaged-tree-id"},
            {"path":"assets/icon.png/foreign.txt","type":"blob","sha":"foreign-id"}]),
        ),
        (
            "unmanaged blob at parent path",
            json!([{"path":"assets","type":"blob","sha":"parent-id"}]),
        ),
        (
            "managed README.md replaced by tree",
            json!([
            {"path":"README.md","type":"tree","sha":"readme-tree-id"},
            {"path":"README.md/foreign.txt","type":"blob","sha":"readme-foreign-id"}]),
        ),
    ];
    for (label, tree) in cases {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path().to_str().unwrap();
        save_project(root);
        let mut replies = valid_existing_repository_replies();
        replies.extend([
            json_reply("200 OK", repo("fixture-user", "lzpmarket-demo", 11, false)),
            json_reply("200 OK", json!({"object":{"sha":"head-id"}})),
            json_reply("200 OK", json!({"tree":{"sha":"tree-id"}})),
            json_reply("200 OK", json!({"truncated":false,"tree":tree})),
        ]);
        let (origin, server) = fixture_bytes(replies);
        assert_eq!(associate(root, &origin)["ok"], true, "{label}");
        let response = dispatch(
            json!({"action":"github_publish","storageRoot":root,"id":"demo","githubSession":github(),"testOrigin":origin}),
        );
        assert_eq!(response["ok"], false, "{label}");
        assert_eq!(
            response["error"]["code"], "github_unmanaged_path",
            "{label}"
        );
        let requests = server.join().unwrap();
        assert_eq!(requests.len(), 8, "{label}");
        assert!(
            !requests
                .iter()
                .any(|request| request.starts_with("POST ") || request.starts_with("PATCH ")),
            "{label}"
        );
    }
}
#[test]
fn test_github_market_update_response_must_confirm_requested_commit() {
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path().to_str().unwrap();
    save_project(root);
    let (origin, server) = fixture(vec![
        ("404 Not Found", json!({"message":"Not Found"})),
        (
            "201 Created",
            repo("fixture-user", "lzpmarket-demo", 11, false),
        ),
        ("200 OK", repo("fixture-user", "lzpmarket-demo", 11, false)),
        ("200 OK", json!({"object":{"sha":"head-id"}})),
        ("200 OK", json!({"tree":{"sha":"tree-id"}})),
        ("200 OK", json!({"truncated":false,"tree":[]})),
        ("201 Created", json!({"sha":"blob-1"})),
        ("201 Created", json!({"sha":"blob-2"})),
        ("201 Created", json!({"sha":"blob-3"})),
        ("201 Created", json!({"sha":"blob-4"})),
        ("201 Created", json!({"sha":"new-tree"})),
        ("201 Created", json!({"sha":"new-commit"})),
        ("200 OK", json!({"object":{"sha":"head-id"}})),
        ("200 OK", json!({"object":{"sha":"different-commit"}})),
    ]);
    let response = dispatch(
        json!({"action":"github_publish","storageRoot":root,"id":"demo","githubSession":github(),"testOrigin":origin}),
    );
    assert_eq!(response["ok"], true);
    assert_eq!(response["data"]["status"], "unconfirmed");
    assert_eq!(response["data"]["published"], false);
    let binding = dispatch(
        json!({"action":"github_binding","storageRoot":root,"id":"demo","login":"fixture-user"}),
    );
    assert_eq!(binding["data"]["published"], false);
    assert_eq!(server.join().unwrap().len(), 14);
}

const STAR_TOKEN: &str = "fixture-access-token";

fn star_session(login: &str) -> Value {
    json!({ "login": login, "bearer": if login == "other-user" { "fixture-access-token-other" } else { STAR_TOKEN } })
}

fn dispatch_market(command: Value) -> Value {
    serde_json::from_str(&crate::parser_dispatch_json(
        &json!({"op": "lzp_market", "command": command}).to_string(),
    ))
    .unwrap()
}

#[test]
fn test_github_market_stars_info_cached_and_force() {
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path().to_str().unwrap();
    save_project(root);
    let url = "https://github.com/fixture-user/lzpmarket-demo";
    let replies = vec![
        json_reply(
            "200 OK",
            json!({"full_name": "fixture-user/lzpmarket-demo", "stargazers_count": 2}),
        ),
        json_reply(
            "200 OK",
            json!({"full_name": "fixture-user/lzpmarket-demo", "stargazers_count": 5}),
        ),
    ];
    let (origin, server) = fixture_bytes(replies);
    let command = |force: bool| {
        json!({
            "action": "github_info",
            "storageRoot": root,
            "url": url,
            "force": force,
            "testOrigin": origin,
        })
    };

    let first = dispatch_market(command(false));
    assert_eq!(first["ok"], true);
    assert_eq!(first["data"]["stars"], 2);
    assert_eq!(first["data"]["repositoryUrl"], url);

    let cached = dispatch_market(command(false));
    assert_eq!(cached["data"]["stars"], 2);

    let forced = dispatch_market(command(true));
    assert_eq!(forced["data"]["stars"], 5);

    let requests = server.join().unwrap();
    assert_eq!(requests.len(), 2);
    assert!(requests.iter().all(|request| request.starts_with("GET ")));
    assert!(requests
        .iter()
        .all(|request| request.contains("/repos/fixture-user/lzpmarket-demo")));
    assert!(requests
        .iter()
        .all(|request| !request.to_ascii_lowercase().contains("authorization:")));
    let cache = std::fs::read_to_string(
        directory
            .path()
            .join("data/library/github-info/fixture-user_lzpmarket-demo.json"),
    )
    .unwrap();
    assert!(cache.contains("\"count\":5"));
    assert!(!cache.to_ascii_lowercase().contains("bearer"));
    assert_no_credential(directory.path());
}

#[test]
fn test_github_market_stars_authenticated_toggle() {
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path().to_str().unwrap();
    save_project(root);
    let url = "https://github.com/fixture-user/lzpmarket-demo";
    let (origin, server) = fixture_bytes(vec![
        ("204 No Content", Vec::new()),
        ("404 Not Found", Vec::new()),
        ("204 No Content", Vec::new()),
        ("204 No Content", Vec::new()),
        ("204 No Content", Vec::new()),
        ("404 Not Found", Vec::new()),
    ]);
    let star = |login: &str, starred: Value| {
        json!({
            "action": "github_star",
            "storageRoot": root,
            "url": url,
            "githubSession": star_session(login),
            "starred": starred,
            "testOrigin": origin,
        })
    };

    let first = dispatch_market(star("fixture-user", Value::Null));
    assert_eq!(first["ok"], true);
    assert_eq!(first["data"]["starred"], true);

    let switched = dispatch_market(star("other-user", Value::Null));
    assert_eq!(switched["data"]["starred"], false);

    let starred = dispatch_market(star("fixture-user", json!(true)));
    assert_eq!(starred["data"]["starred"], true);

    let unstarred = dispatch_market(star("fixture-user", json!(false)));
    assert_eq!(unstarred["data"]["starred"], false);

    let requests = server.join().unwrap();
    assert_eq!(requests.len(), 6);
    assert!(!requests
        .iter()
        .any(|request| request.starts_with("POST ") || request.starts_with("PATCH ")));
    let authorized = |request: &String| {
        request
            .to_ascii_lowercase()
            .contains(&format!("authorization: bearer {STAR_TOKEN}"))
    };
    assert!(authorized(&requests[0]));
    assert!(requests[0].starts_with("GET "));
    assert!(requests[1]
        .to_ascii_lowercase()
        .contains("authorization: bearer fixture-access-token-other"));
    assert!(requests[1].starts_with("GET "));
    assert!(requests[2].starts_with("PUT "));
    assert!(requests[4].starts_with("DELETE "));
    assert!(requests
        .iter()
        .all(|request| request.contains("/user/starred/fixture-user/lzpmarket-demo")));
    assert_no_credential(directory.path());
}

#[test]
fn test_github_market_stars_reject_unconfirmed() {
    struct Case {
        replies: Vec<(&'static str, Vec<u8>)>,
        starred: Option<bool>,
        code: &'static str,
        requests: usize,
    }
    let cases = [
        Case {
            replies: vec![("401 Unauthorized", Vec::new())],
            starred: None,
            code: "github_star_unauthorized",
            requests: 1,
        },
        Case {
            replies: vec![("401 Unauthorized", Vec::new())],
            starred: Some(true),
            code: "github_star_unauthorized",
            requests: 1,
        },
        Case {
            replies: vec![("500 Internal Server Error", Vec::new())],
            starred: Some(true),
            code: "github_star_failed",
            requests: 1,
        },
        Case {
            replies: vec![
                ("204 No Content", Vec::new()),
                ("500 Internal Server Error", Vec::new()),
            ],
            starred: Some(true),
            code: "github_star_unconfirmed",
            requests: 2,
        },
        Case {
            replies: vec![
                ("204 No Content", Vec::new()),
                ("404 Not Found", Vec::new()),
            ],
            starred: Some(true),
            code: "github_star_unconfirmed",
            requests: 2,
        },
    ];
    for case in cases {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path().to_str().unwrap();
        save_project(root);
        let (origin, server) = fixture_bytes(case.replies);
        let response = dispatch_market(json!({
            "action": "github_star",
            "storageRoot": root,
            "url": "https://github.com/fixture-user/lzpmarket-demo",
            "githubSession": star_session("fixture-user"),
            "starred": case.starred,
            "testOrigin": origin,
        }));
        assert_eq!(response["ok"], false, "{}", case.code);
        assert_eq!(response["error"]["code"], case.code);
        let requests = server.join().unwrap();
        assert_eq!(requests.len(), case.requests, "{}", case.code);
        assert!(!requests
            .iter()
            .any(|request| request.starts_with("POST ") || request.starts_with("PATCH ")));
        assert_no_credential(directory.path());
    }
}
