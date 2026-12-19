//! Catalog batch collection contract tests; localhost is a test-only source.
use super::{
    handle_registry, rate_limit::RateLimiter, resolve::DirectExchangeDelays, source_registry, url,
    LibraryService,
};
use crate::model::Command;
use serde_json::{json, Value};
use std::{
    io::{Read, Write},
    net::TcpListener,
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc, Mutex,
    },
    thread::{self, JoinHandle},
    time::Duration,
};

fn service(origin: &str) -> LibraryService {
    LibraryService {
        policy: url::SecurityPolicy::Test {
            origin: origin.into(),
        },
        limiter: Arc::new(RateLimiter::new(Duration::ZERO)),
        exchange_delays: DirectExchangeDelays::ZERO,
    }
}
fn execute(service: &LibraryService, request: Value) -> crate::error::CoreResult<Value> {
    let command: Command =
        serde_json::from_value(request).expect("catalog_collect wire must be accepted");
    service.execute(command, None)
}
fn call(service: &LibraryService, root: &str, targets: Value, recursive: bool) -> Value {
    execute(service, json!({"op":"catalog_collect", "storageRoot":root, "targets":targets, "recursive":recursive, "operationId":"collect-fixture"})).unwrap()
}
fn item_ref(item: &Value) -> Value {
    json!({"sourceId":item["sourceId"], "title":item["title"], "url":item["url"], "shareUrl":item["shareUrl"], "folderId":item["folderId"], "isFolder":item["isFolder"]})
}
fn no_secrets(result: &Value) {
    let text = result.to_string();
    assert!(
        !text.contains("\"accessCode\"")
            && !text.contains("\"password\"")
            && !text.contains("fixture-secret")
    );
}
fn local(root: &str) {
    source_registry::with_registry(root, |registry| {
        registry.import_rules_bytes(0, br#"{"version":2,"sources":[{"v":2,"id":"local:collect-fixture","kind":1,"title":"Collection","members":[{"id":"folder","kind":3,"title":"Folder"},{"id":"one","parent":"folder","kind":1,"title":"One","url":"https://www.lanzoux.com/ifile-one"},{"id":"sub","parent":"folder","kind":3,"title":"Sub"},{"id":"two","parent":"sub","kind":1,"title":"Two","url":"https://www.lanzoux.com/ifile-two"},{"id":"outside","kind":1,"title":"Outside","url":"https://www.lanzoux.com/ifile-outside"}]}]}"#)?;
        Ok(())
    }).unwrap();
}
fn titles(value: &Value) -> Vec<String> {
    let mut result: Vec<_> = value["files"]
        .as_array()
        .unwrap()
        .iter()
        .map(|item| item["title"].as_str().unwrap().to_owned())
        .collect();
    result.sort();
    result
}
#[test]
fn test_plus_catalog_collect_local_folder_and_overlapping_composite() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().to_str().unwrap();
    local(root);
    let service = service("http://127.0.0.1:1");
    let direct = call(
        &service,
        root,
        json!([{"nodeId":"local:collect-fixture::folder"}]),
        false,
    );
    assert_eq!(titles(&direct), ["One"]);
    let recursive = call(
        &service,
        root,
        json!([{"nodeId":"local:collect-fixture::folder"}, {"nodeId":"local:collect-fixture::sub"}, {"nodeId":"local:collect-fixture::one"}]),
        true,
    );
    assert_eq!(titles(&recursive), ["One", "Two"]);
    let composite = call(
        &service,
        root,
        json!([{"nodeId":"local:collect-fixture"}, {"nodeId":"local:collect-fixture::folder"}]),
        true,
    );
    assert_eq!(titles(&composite), ["One", "Outside", "Two"]);
    no_secrets(&recursive);
    for item in recursive["files"].as_array().unwrap() {
        let reference = item_ref(item);
        assert!(reference["sourceId"].as_str().unwrap().starts_with("item:"));
        let selected: super::CatalogItemRef = serde_json::from_value(reference.clone()).unwrap();
        let target = service
            .catalog_target(root, String::new(), Some(selected))
            .unwrap();
        assert!(!target.is_folder);
        let shared = execute(&service, json!({"op":"catalog_collection", "storageRoot":root, "action":{"action":"share", "itemRef":reference}})).unwrap();
        assert_eq!(shared["shareUrl"], target.share_url);
    }
}

struct Server {
    origin: String,
    stop: Arc<AtomicBool>,
    trace: Arc<Mutex<Vec<String>>>,
    worker: Option<JoinHandle<()>>,
}
impl Server {
    fn start() -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let origin = format!("http://{}", listener.local_addr().unwrap());
        let stop = Arc::new(AtomicBool::new(false));
        let trace = Arc::new(Mutex::new(Vec::new()));
        let stopped = stop.clone();
        let requests = trace.clone();
        let worker = thread::spawn(move || {
            while !stopped.load(Ordering::SeqCst) {
                let (mut stream, _) = match listener.accept() {
                    Ok(value) => value,
                    Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(2));
                        continue;
                    }
                    Err(error) => panic!("fixture accept: {error}"),
                };
                stream
                    .set_read_timeout(Some(Duration::from_secs(2)))
                    .unwrap();
                let mut bytes = Vec::new();
                let mut chunk = [0_u8; 8192];
                loop {
                    let count = stream.read(&mut chunk).unwrap_or(0);
                    if count == 0 {
                        break;
                    }
                    bytes.extend_from_slice(&chunk[..count]);
                    if let Some(end) = bytes.windows(4).position(|part| part == b"\r\n\r\n") {
                        let headers = String::from_utf8_lossy(&bytes[..end]);
                        let length = headers
                            .lines()
                            .find_map(|line| {
                                line.to_ascii_lowercase()
                                    .strip_prefix("content-length:")
                                    .and_then(|s| s.trim().parse::<usize>().ok())
                            })
                            .unwrap_or(0);
                        if bytes.len() >= end + 4 + length {
                            break;
                        }
                    }
                }
                let request = String::from_utf8_lossy(&bytes);
                requests.lock().unwrap().push(request.to_string());
                let body = if request.starts_with("GET ") {
                    r#"<title>Fixture</title><script>var token='x';const files={url:'/filemoreajax.php?file=9'};const folders={url:'/foldermoreajax.php?file=9'};</script>"#
                } else if request.starts_with("POST /filemoreajax.php") {
                    r#"{"zt":1,"text":[{"id":"result","name_all":"inside.apk"}]}"#
                } else {
                    r#"{"zt":2}"#
                };
                let _ = write!(
                    stream,
                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
            }
        });
        Self {
            origin,
            stop,
            trace,
            worker: Some(worker),
        }
    }
}
impl Drop for Server {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        if let Some(worker) = self.worker.take() {
            worker.join().unwrap();
        }
    }
}

#[test]
fn test_plus_catalog_collect_remote_child_is_scoped_and_refs_are_trusted() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().to_str().unwrap();
    let request: super::WorkspaceRequest = serde_json::from_value(json!({"action":"initialize", "sources":[{"sourceId":"ws", "title":"Workspace", "shareUrl":"https://www.lanzoux.com/bworkspace", "accessCode":"fixture-secret", "category":"Tools"}], "preferences":super::workspace::WorkspacePreferences::default()})).unwrap();
    super::workspace::execute(root, request).unwrap();
    let server = Server::start();
    let service = service(&server.origin);
    let url = format!("{}/source#lanzou-folder=42", server.origin);
    let handle = handle_registry::register(handle_registry::HandleTarget {
        source_id: "ws".into(),
        title: "Selected child".into(),
        url: url.clone(),
        share_url: url,
        is_folder: true,
        single_software: false,
        password: "fixture-secret".into(),
    })
    .unwrap();
    let selected = json!({"sourceId":handle, "title":"untrusted", "url":"https://example.org/forged", "shareUrl":"https://example.org/forged", "folderId":"", "isFolder":true});
    let result = call(
        &service,
        root,
        json!([{"itemRef":selected.clone()}, {"itemRef":selected}]),
        true,
    );
    assert_eq!(titles(&result), ["inside.apk"]);
    no_secrets(&result);
    let trace = server.trace.lock().unwrap();
    let posts: Vec<_> = trace.iter().filter(|s| s.starts_with("POST ")).collect();
    assert!(!posts.is_empty());
    assert!(
        posts.iter().all(|s| s.contains("folder_id=42")),
        "all requests must remain in the selected subtree"
    );
    drop(trace);
    let item = &result["files"][0];
    let reference = item_ref(item);
    let trusted: super::CatalogItemRef = serde_json::from_value(reference.clone()).unwrap();
    let target = service
        .catalog_target(root, String::new(), Some(trusted))
        .unwrap();
    assert!(!target.is_folder);
    let shared = execute(&service, json!({"op":"catalog_collection", "storageRoot":root, "action":{"action":"share", "itemRef":reference}})).unwrap();
    assert_eq!(shared["shareUrl"], target.share_url);
    let error = execute(&service, json!({"op":"catalog_download", "storageRoot":root, "itemRef":item_ref(item), "destinationDirectory":"", "operationId":"collect-download-child"})).unwrap_err();
    assert!(error.message.contains("destinationDirectory"), "{error:?}");
}
#[test]
fn test_plus_catalog_collect_invalid_target_fails_explicitly() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().to_str().unwrap();
    let service = service("http://127.0.0.1:1");
    let result = execute(
        &service,
        json!({"op":"catalog_collect", "storageRoot":root, "targets":[{"nodeId":"missing:node"}], "recursive":true}),
    );
    assert!(result.is_err());
    let result = execute(
        &service,
        json!({"op":"catalog_collect", "storageRoot":root, "targets":[{"itemRef":{"sourceId":"item:missing","title":"forged","url":"https://example.org/forged","shareUrl":"","folderId":"","isFolder":false}}], "recursive":true}),
    );
    assert!(result.is_err());
}
