//! Background index contract tests using local HTTP and temporary storage.

use super::{
    handle_registry, rate_limit::RateLimiter, resolve::DirectExchangeDelays, url, LibraryService,
};
use crate::{model::Command, operation};
use serde_json::{json, Value};
use std::{
    fs,
    io::{Read, Write},
    net::TcpListener,
    sync::{
        atomic::{AtomicBool, AtomicUsize, Ordering},
        Arc, Mutex,
    },
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};

fn call(service: &LibraryService, value: Value) -> Value {
    let command: Command = serde_json::from_value(value)
        .expect("background-index command must be accepted by the core wire contract");
    service
        .execute(command, None)
        .expect("background-index command must succeed")
}

struct Server {
    origin: String,
    listener: Option<TcpListener>,
    stop: Arc<AtomicBool>,
    requests: Arc<AtomicUsize>,
    hold: Arc<AtomicBool>,
    entered: Arc<AtomicBool>,
    multipage: Arc<AtomicBool>,
    file_pages: Arc<AtomicUsize>,
    fail: Arc<AtomicBool>,
    fail_first_folder: Arc<AtomicBool>,
    trace: Arc<Mutex<Vec<String>>>,
    worker: Option<JoinHandle<()>>,
}

impl Server {
    fn bound() -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        Self {
            origin: format!("http://{}", listener.local_addr().unwrap()),
            listener: Some(listener),
            stop: Arc::new(AtomicBool::new(false)),
            requests: Arc::new(AtomicUsize::new(0)),
            hold: Arc::new(AtomicBool::new(false)),
            entered: Arc::new(AtomicBool::new(false)),
            multipage: Arc::new(AtomicBool::new(false)),
            file_pages: Arc::new(AtomicUsize::new(0)),
            fail: Arc::new(AtomicBool::new(false)),
            fail_first_folder: Arc::new(AtomicBool::new(false)),
            trace: Arc::new(Mutex::new(Vec::new())),
            worker: None,
        }
    }
    fn start(&mut self) {
        let listener = self.listener.take().unwrap();
        let stop = self.stop.clone();
        let requests = self.requests.clone();
        let hold = self.hold.clone();
        let entered = self.entered.clone();
        let multipage = self.multipage.clone();
        let file_pages = self.file_pages.clone();
        let fail = self.fail.clone();
        let fail_first_folder = self.fail_first_folder.clone();
        let trace = self.trace.clone();
        self.worker = Some(thread::spawn(move || {
            while !stop.load(Ordering::SeqCst) {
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
                    let read = stream.read(&mut chunk).unwrap_or(0);
                    if read == 0 {
                        break;
                    }
                    bytes.extend_from_slice(&chunk[..read]);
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
                trace.lock().unwrap().push(request.to_string());
                let body = if request.starts_with("GET ") {
                    r#"<title>Fixture</title><script>var token='x';const files={url:'/filemoreajax.php?file=9'};const folders={url:'/foldermoreajax.php?file=9'};</script>"#.to_owned()
                } else {
                    requests.fetch_add(1, Ordering::SeqCst);
                    let is_file = request.starts_with("POST /filemoreajax.php");
                    let page = if is_file {
                        file_pages.fetch_add(1, Ordering::SeqCst) + 1
                    } else {
                        0
                    };
                    if !multipage.load(Ordering::SeqCst) || page >= 2 {
                        entered.store(true, Ordering::SeqCst);
                        while hold.load(Ordering::SeqCst) && !stop.load(Ordering::SeqCst) {
                            thread::sleep(Duration::from_millis(2));
                        }
                    }
                    if !is_file {
                        r#"{"zt":2}"#.to_owned()
                    } else if multipage.load(Ordering::SeqCst) && page == 1 {
                        let items: Vec<_> = (0..50).map(|n| json!({"id":format!("first{n}"),"name_all":format!("needle first {n}.apk")})).collect();
                        json!({"zt":1,"text":items}).to_string()
                    } else {
                        r#"{"zt":1,"text":[{"id":"result","name_all":"needle fixture.apk"}]}"#
                            .to_owned()
                    }
                };
                let code = if !request.starts_with("GET ")
                    && (fail.load(Ordering::SeqCst)
                        || (fail_first_folder.load(Ordering::SeqCst)
                            && request.contains("folder_id=42")))
                {
                    "503 Service Unavailable"
                } else {
                    "200 OK"
                };
                let _ = write!(
                    stream,
                    "HTTP/1.1 {code}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
            }
        }));
    }
}

fn confirmed_child(root: &str, origin: &str) -> String {
    confirmed_folder(root, origin, "42")
}

// Test-only injection of a target that a successful core browse would register.
// `ws` is the real persisted workspace parent; localhost is exclusively the
// SecurityPolicy::Test fixture, and is never accepted from production Dart.
fn confirmed_folder(root: &str, origin: &str, folder: &str) -> String {
    handle_registry::register_scoped(
        handle_registry::HandleTarget {
            source_id: "ws".into(),
            title: "Selected child".into(),
            url: format!("{origin}/source#lanzou-folder={folder}"),
            share_url: format!("{origin}/source#lanzou-folder={folder}"),
            is_folder: true,
            single_software: false,
            password: "fixture-secret".into(),
        },
        handle_registry::ScopeParent {
            domain: handle_registry::ScopeDomain::Workspace,
            storage_root: root.into(),
            parent_id: "ws".into(),
            parent_url: "https://www.lanzoux.com/bworkspace".into(),
        },
    )
    .unwrap()
}

#[test]
fn test_plus_background_rejects_forged_and_nonfolder_remote_handles() {
    let root = tempfile::tempdir().unwrap();
    let root_text = root.path().to_str().unwrap();
    workspace(root_text);
    let server = Server::bound();
    let service = service(&server.origin);
    let file = handle_registry::register_scoped(
        handle_registry::HandleTarget {
            source_id: "ws".into(),
            title: "File".into(),
            url: format!("{}/file", server.origin),
            share_url: format!("{}/file", server.origin),
            is_folder: false,
            single_software: true,
            password: "fixture-secret".into(),
        },
        handle_registry::ScopeParent {
            domain: handle_registry::ScopeDomain::Workspace,
            storage_root: root_text.into(),
            parent_id: "ws".into(),
            parent_url: "https://www.lanzoux.com/bworkspace".into(),
        },
    )
    .unwrap();
    let unbound = handle_registry::register(handle_registry::HandleTarget {
        source_id: "ws".into(),
        title: "Unbound".into(),
        url: format!("{}/source", server.origin),
        share_url: format!("{}/source", server.origin),
        is_folder: true,
        single_software: false,
        password: "fixture-secret".into(),
    })
    .unwrap();
    for handle in [file, unbound, format!("item:{}", "A".repeat(32))] {
        let command: Command = serde_json::from_value(json!({"op":"index_configure", "storageRoot":root_text,
            "enabled":true, "paths":[{"kind":"remote", "id":handle}], "categories":[], "recursive":false})).unwrap();
        assert!(
            service.execute(command, None).is_err(),
            "untrusted or file handle must be rejected"
        );
    }
}

#[test]
fn test_plus_background_deleted_parent_invalidates_persisted_remote_scope() {
    let root = tempfile::tempdir().unwrap();
    let root_text = root.path().to_str().unwrap();
    workspace(root_text);
    let mut server = Server::bound();
    let service = service(&server.origin);
    let child = confirmed_child(root_text, &server.origin);
    configure(
        &service,
        root_text,
        json!([{"kind":"remote","id":child}]),
        json!([]),
    );
    let remove: super::WorkspaceRequest =
        serde_json::from_value(json!({"action":"remove_sources", "sourceIds":["ws"]})).unwrap();
    super::workspace::execute(root_text, remove).unwrap();
    server.start();
    let start_command: Command =
        serde_json::from_value(json!({"op":"index_start", "storageRoot":root_text,
        "operationId":"background-deleted-parent", "force":false, "userRequested":true}))
        .unwrap();
    if service.execute(start_command, None).is_ok() {
        let failed = wait_terminal(&service, root_text);
        assert_ne!(failed["state"], "succeeded", "{failed}");
        assert_eq!(failed["completed"], 0);
    }
    assert!(server.trace.lock().unwrap().is_empty());
}

#[test]
fn test_plus_background_changed_parent_invalidates_persisted_remote_scope() {
    let root = tempfile::tempdir().unwrap();
    let root_text = root.path().to_str().unwrap();
    workspace(root_text);
    let mut server = Server::bound();
    let service = service(&server.origin);
    let child = confirmed_child(root_text, &server.origin);
    configure(
        &service,
        root_text,
        json!([{"kind":"remote","id":child}]),
        json!([]),
    );
    let update: super::WorkspaceRequest = serde_json::from_value(json!({"action":"upsert_source", "source":{
        "sourceId":"ws", "title":"Replacement", "shareUrl":"https://www.lanzoux.com/breplacement", "accessCode":"fixture-secret", "category":"Tools"
    }})).unwrap();
    super::workspace::execute(root_text, update).unwrap();
    server.start();
    let command: Command =
        serde_json::from_value(json!({"op":"index_start", "storageRoot":root_text,
        "operationId":"background-changed-parent", "force":false, "userRequested":true}))
        .unwrap();
    if service.execute(command, None).is_ok() {
        let failed = wait_terminal(&service, root_text);
        assert_ne!(failed["state"], "succeeded", "{failed}");
        assert_eq!(failed["completed"], 0);
    }
    assert!(server.trace.lock().unwrap().is_empty());
}

fn wait_flag(flag: &AtomicBool) {
    let deadline = Instant::now() + Duration::from_secs(10);
    while !flag.load(Ordering::SeqCst) {
        assert!(
            Instant::now() < deadline,
            "fixture did not receive directory request"
        );
        thread::sleep(Duration::from_millis(5));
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

fn service(origin: &str) -> LibraryService {
    LibraryService {
        policy: url::SecurityPolicy::Test {
            origin: origin.into(),
        },
        limiter: Arc::new(RateLimiter::new(Duration::ZERO)),
        exchange_delays: DirectExchangeDelays::ZERO,
    }
}

fn workspace(root: &str) {
    let request: super::WorkspaceRequest = serde_json::from_value(json!({
        "action":"initialize", "sources":[{"sourceId":"ws", "title":"Workspace",
            "shareUrl":"https://www.lanzoux.com/bworkspace", "accessCode":"fixture-secret", "category":"Tools"}],
        "preferences": super::workspace::WorkspacePreferences::default()
    })).unwrap();
    super::workspace::execute(root, request).unwrap();
}

fn persisted_text(root: &std::path::Path) -> String {
    let mut directories = vec![root.to_path_buf()];
    let mut text = String::new();
    while let Some(directory) = directories.pop() {
        for entry in fs::read_dir(directory).unwrap().filter_map(Result::ok) {
            let path = entry.path();
            if path.is_dir() {
                directories.push(path);
            } else if let Ok(contents) = fs::read_to_string(path) {
                text.push_str(&contents);
                text.push('\n');
            }
        }
    }
    text
}

fn status(service: &LibraryService, root: &str) -> Value {
    call(service, json!({"op":"index_status","storageRoot":root}))
}

fn wait_terminal(service: &LibraryService, root: &str) -> Value {
    let deadline = Instant::now() + Duration::from_secs(15);
    loop {
        let state = status(service, root);
        if matches!(
            state["state"].as_str(),
            Some("succeeded" | "failed" | "cancelled")
        ) {
            return state;
        }
        assert!(Instant::now() < deadline, "index never finished: {state}");
        thread::sleep(Duration::from_millis(10));
    }
}

fn configure(service: &LibraryService, root: &str, paths: Value, categories: Value) -> Value {
    call(
        service,
        json!({"op":"index_configure","storageRoot":root,"enabled":true,
        "paths":paths,"categories":categories,"recursive":false}),
    )
}

fn start(service: &LibraryService, root: &str, id: &str, force: bool, user: bool) -> Value {
    call(
        service,
        json!({"op":"index_start","storageRoot":root,"operationId":id,
        "force":force,"userRequested":user}),
    )
}

// Invoked by the parent test in a fresh process, so its handle registry starts empty.
#[test]
#[ignore]
fn plus_background_restart_child() {
    let root = std::env::var("PLUS_BACKGROUND_TEST_ROOT").unwrap();
    let origin = std::env::var("PLUS_BACKGROUND_TEST_ORIGIN").unwrap();
    let service = service(&origin);
    let snapshot = status(&service, &root);
    assert_eq!(snapshot["paths"].as_array().unwrap().len(), 1);
    assert!(!snapshot.to_string().contains("fixture-secret"));
    start(&service, &root, "background-child-test", false, true);
    let finished = wait_terminal(&service, &root);
    assert_eq!(finished["state"], "succeeded");
    assert_eq!(finished["completed"], 1);
}

#[test]
fn test_plus_background_confirmed_remote_scope_survives_reopen_without_credentials_or_handle() {
    let root = tempfile::tempdir().unwrap();
    let root_text = root.path().to_str().unwrap();
    workspace(root_text);
    let mut server = Server::bound();
    let service = service(&server.origin);
    let handle = confirmed_child(root_text, &server.origin);
    let configured = configure(
        &service,
        root_text,
        json!([{"kind":"remote","id":handle.clone()}]),
        json!(["Tools"]),
    );
    assert!(!configured.to_string().contains("fixture-secret"));
    let snapshot = status(&service, root_text);
    assert!(!snapshot.to_string().contains("fixture-secret"));
    assert!(!snapshot.to_string().contains(&handle));
    assert_eq!(snapshot["paths"].as_array().unwrap().len(), 1);
    let persisted_id = snapshot["paths"][0]["id"].as_str().unwrap();
    assert_ne!(persisted_id, handle);
    let resaved = configure(
        &service,
        root_text,
        json!([{"kind":"remote","id":persisted_id}]),
        json!(["Tools"]),
    );
    assert!(!resaved.to_string().contains("fixture-secret"));
    server.start();
    let test_module = module_path!().split_once("::").unwrap().1;
    let child_test = format!("{test_module}::plus_background_restart_child");
    let child = std::process::Command::new(std::env::current_exe().unwrap())
        .args(["--ignored", "--exact", &child_test])
        .env("PLUS_BACKGROUND_TEST_ROOT", root_text)
        .env("PLUS_BACKGROUND_TEST_ORIGIN", &server.origin)
        .output()
        .unwrap();
    assert!(
        child.status.success(),
        "fresh-process background-index helper failed"
    );
    assert!(
        String::from_utf8_lossy(&child.stdout).contains("1 passed"),
        "fresh-process helper was not executed"
    );
    assert!(server.requests.load(Ordering::SeqCst) > 0);
    assert!(server
        .trace
        .lock()
        .unwrap()
        .iter()
        .any(|request| request.contains("folder_id=42")));
    let persisted = persisted_text(root.path());
    // Existing workspace.json legitimately owns the credential; the index configuration must not duplicate it.
    assert_eq!(persisted.matches("fixture-secret").count(), 1);
    assert!(!persisted.contains(&handle));
}

#[test]
fn test_plus_background_disabled_scope_never_starts_network_and_status_roundtrips() {
    let root = tempfile::tempdir().unwrap();
    let root_text = root.path().to_str().unwrap();
    workspace(root_text);
    let mut server = Server::bound();
    let service = service(&server.origin);
    let paths = json!([{"kind":"workspace","id":"ws"}]);
    configure(&service, root_text, paths.clone(), json!(["Tools"]));
    call(
        &service,
        json!({"op":"index_configure","storageRoot":root_text,"enabled":false,
        "paths":paths,"categories":["Tools"],"recursive":false}),
    );
    server.start();
    let current = status(&service, root_text);
    assert_eq!(current["enabled"], false);
    assert_eq!(current["categories"], json!(["Tools"]));
    assert_eq!(current["paths"][0]["id"], "ws");
    thread::sleep(Duration::from_millis(100));
    assert_eq!(server.requests.load(Ordering::SeqCst), 0);
}

#[test]
fn test_plus_background_disabled_auto_allows_explicit_manual_refresh() {
    let root = tempfile::tempdir().unwrap();
    let root_text = root.path().to_str().unwrap();
    workspace(root_text);
    let mut server = Server::bound();
    let service = service(&server.origin);
    let child = confirmed_child(root_text, &server.origin);
    call(
        &service,
        json!({"op":"index_configure","storageRoot":root_text,"enabled":false,
            "paths":[{"kind":"remote","id":child}],"categories":[],"recursive":false}),
    );
    server.start();
    start(
        &service,
        root_text,
        "background-disabled-auto",
        false,
        false,
    );
    thread::sleep(Duration::from_millis(100));
    assert!(server.trace.lock().unwrap().is_empty());
    start(
        &service,
        root_text,
        "background-disabled-manual",
        true,
        true,
    );
    let finished = wait_terminal(&service, root_text);
    assert_eq!(finished["state"], "succeeded", "{finished}");
    assert_eq!(finished["completed"], 1);
    assert!(server.requests.load(Ordering::SeqCst) > 0);
    assert!(!status(&service, root_text)["enabled"].as_bool().unwrap());
}

#[test]
fn test_plus_background_workspace_and_catalog_scope_union_respects_category_membership() {
    let root = tempfile::tempdir().unwrap();
    let root_text = root.path().to_str().unwrap();
    workspace(root_text);
    super::source_registry::with_registry(root_text, |registry| {
        registry.import_rules_bytes(0, br#"{"version":2,"sources":[{"v":2,"id":"local:collection","kind":1,"title":"Collection","members":[{"id":"folder","kind":3,"title":"Marked folder"},{"id":"inside","parent":"folder","kind":2,"title":"Inside","url":"https://www.lanzoux.com/binside"},{"id":"outside","kind":2,"title":"Outside","url":"https://www.lanzoux.com/boutside"}]}]}"#)?;
        registry.set_node_categories(1, "local:collection::folder", vec!["Tools".into()])?;
        Ok(())
    }).unwrap();
    let server = Server::bound();
    let service = service(&server.origin);
    configure(
        &service,
        root_text,
        json!([
            {"kind":"workspace","id":"ws"},
            {"kind":"catalog","id":"local:collection::folder"}
        ]),
        json!(["Tools", "Books"]),
    );
    let snapshot = status(&service, root_text);
    assert_eq!(
        snapshot["total"], 2,
        "workspace root plus selected folder descendant only: {snapshot}"
    );
    assert_eq!(snapshot["paths"].as_array().unwrap().len(), 2);
    assert_eq!(snapshot["categories"], json!(["Tools", "Books"]));
}

#[test]
fn test_plus_background_pause_then_disable_cancels_old_scope_before_publication() {
    let root = tempfile::tempdir().unwrap();
    let root_text = root.path().to_str().unwrap();
    workspace(root_text);
    let mut server = Server::bound();
    let service = service(&server.origin);
    let child = confirmed_child(root_text, &server.origin);
    configure(
        &service,
        root_text,
        json!([{"kind":"remote","id":child}]),
        json!([]),
    );
    server.hold.store(true, Ordering::SeqCst);
    server.start();
    start(
        &service,
        root_text,
        "background-pause-disable-test",
        false,
        true,
    );
    wait_flag(&server.entered);
    let paused = operation::pause("background-pause-disable-test").unwrap();
    assert_eq!(paused["state"], "paused");
    server.hold.store(false, Ordering::SeqCst);
    thread::sleep(Duration::from_millis(100));
    assert_eq!(status(&service, root_text)["completed"], 0);
    call(
        &service,
        json!({"op":"index_configure","storageRoot":root_text,"enabled":false,
        "paths":[],"categories":[],"recursive":false}),
    );
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        let state = operation::status("background-pause-disable-test").unwrap();
        if state["state"] == "cancelled" {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "disabled operation did not cancel: {state}"
        );
        thread::sleep(Duration::from_millis(5));
    }
    let current = status(&service, root_text);
    assert_eq!(current["enabled"], false);
    assert_eq!(current["completed"], 0);
}

#[test]
fn test_plus_background_partial_is_searchable_without_marking_scope_complete() {
    let root = tempfile::tempdir().unwrap();
    let root_text = root.path().to_str().unwrap();
    workspace(root_text);
    let mut server = Server::bound();
    let service = service(&server.origin);
    let child = confirmed_child(root_text, &server.origin);
    configure(
        &service,
        root_text,
        json!([{"kind":"remote","id":child}]),
        json!([]),
    );
    server.multipage.store(true, Ordering::SeqCst);
    server.hold.store(true, Ordering::SeqCst);
    server.start();
    start(&service, root_text, "background-partial-test", false, true);
    wait_flag(&server.entered);
    assert_eq!(status(&service, root_text)["completed"], 0);
    let search_request = || {
        json!({"op":"library_search", "query":"needle", "sources":[{
        "sourceId":"ws", "title":"Workspace", "shareUrl":format!("{}/source#lanzou-folder=42", server.origin)
    }], "options":{"modeMask":4,"indexStorageRoot":super::workspace::index_root(root_text).unwrap()}})
    };
    let partial = call(&service, search_request());
    assert!(
        partial["items"]
            .as_array()
            .unwrap()
            .iter()
            .any(|item| item["title"]
                .as_str()
                .is_some_and(|title| title.starts_with("needle first"))),
        "{partial}"
    );
    server.hold.store(false, Ordering::SeqCst);
    let completed = wait_terminal(&service, root_text);
    assert_eq!(completed["state"], "succeeded", "{completed}");
    assert_eq!(completed["completed"], 1);
    let result = call(&service, search_request());
    assert!(
        result["items"]
            .as_array()
            .unwrap()
            .iter()
            .any(|item| item["title"] == "needle fixture.apk"),
        "{result}"
    );
    assert!(server.file_pages.load(Ordering::SeqCst) >= 2);
}

#[test]
fn test_plus_background_same_day_incomplete_retries_and_complete_is_throttled() {
    let root = tempfile::tempdir().unwrap();
    let root_text = root.path().to_str().unwrap();
    workspace(root_text);
    let mut server = Server::bound();
    let service = service(&server.origin);
    let child = confirmed_child(root_text, &server.origin);
    configure(
        &service,
        root_text,
        json!([{"kind":"remote","id":child}]),
        json!([]),
    );
    server.fail.store(true, Ordering::SeqCst);
    server.start();
    start(
        &service,
        root_text,
        "background-attempt-failure",
        false,
        false,
    );
    let failed = wait_terminal(&service, root_text);
    assert_eq!(failed["completed"], 0, "{failed}");
    assert_ne!(failed["state"], "succeeded", "{failed}");
    let first_count = server.requests.load(Ordering::SeqCst);
    assert!(first_count > 0);
    server.fail.store(false, Ordering::SeqCst);
    start(
        &service,
        root_text,
        "background-attempt-retry",
        false,
        false,
    );
    let completed = wait_terminal(&service, root_text);
    assert_eq!(completed["state"], "succeeded", "{completed}");
    assert_eq!(completed["completed"], 1);
    let after_retry = server.requests.load(Ordering::SeqCst);
    assert!(after_retry > first_count);
    start(
        &service,
        root_text,
        "background-attempt-daily",
        false,
        false,
    );
    thread::sleep(Duration::from_millis(150));
    assert_eq!(server.requests.load(Ordering::SeqCst), after_retry);
}

#[test]
fn test_plus_background_completed_scope_survives_other_scope_failure_and_retry_skips_it() {
    let root = tempfile::tempdir().unwrap();
    let root_text = root.path().to_str().unwrap();
    workspace(root_text);
    let mut server = Server::bound();
    let service = service(&server.origin);
    let one = confirmed_folder(root_text, &server.origin, "42");
    let two = confirmed_folder(root_text, &server.origin, "43");
    configure(
        &service,
        root_text,
        json!([{"kind":"remote","id":one},{"kind":"remote","id":two}]),
        json!([]),
    );
    server.fail_first_folder.store(true, Ordering::SeqCst);
    server.start();
    start(
        &service,
        root_text,
        "background-independent-first",
        false,
        true,
    );
    let first = wait_terminal(&service, root_text);
    assert_eq!(first["total"], 2, "{first}");
    assert_eq!(first["completed"], 1, "{first}");
    let successful_requests = server
        .trace
        .lock()
        .unwrap()
        .iter()
        .filter(|req| req.contains("folder_id=43"))
        .count();
    assert!(successful_requests > 0);
    server.fail_first_folder.store(false, Ordering::SeqCst);
    start(
        &service,
        root_text,
        "background-independent-retry",
        false,
        false,
    );
    let done = wait_terminal(&service, root_text);
    assert_eq!(done["completed"], 2, "{done}");
    assert_eq!(
        server
            .trace
            .lock()
            .unwrap()
            .iter()
            .filter(|req| req.contains("folder_id=43"))
            .count(),
        successful_requests
    );
}

#[test]
fn test_plus_background_scope_change_cancels_old_task_before_index_write() {
    let root = tempfile::tempdir().unwrap();
    let root_text = root.path().to_str().unwrap();
    workspace(root_text);
    let mut server = Server::bound();
    let service = service(&server.origin);
    let old = confirmed_folder(root_text, &server.origin, "42");
    let new = confirmed_folder(root_text, &server.origin, "43");
    configure(
        &service,
        root_text,
        json!([{"kind":"remote","id":old}]),
        json!([]),
    );
    server.hold.store(true, Ordering::SeqCst);
    server.start();
    start(
        &service,
        root_text,
        "background-old-generation",
        false,
        true,
    );
    wait_flag(&server.entered);
    let before = status(&service, root_text)["generation"].as_u64().unwrap();
    configure(
        &service,
        root_text,
        json!([{"kind":"remote","id":new}]),
        json!([]),
    );
    server.hold.store(false, Ordering::SeqCst);
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        let state = operation::status("background-old-generation").unwrap();
        if state["state"] == "cancelled" {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "old operation did not cancel: {state}"
        );
        thread::sleep(Duration::from_millis(5));
    }
    let current = status(&service, root_text);
    assert!(current["generation"].as_u64().unwrap() > before);
    assert_eq!(current["completed"], 0);
    let result = call(
        &service,
        json!({"op":"library_search", "query":"needle", "sources":[{
        "sourceId":"ws","title":"Workspace", "shareUrl":format!("{}/source#lanzou-folder=42", server.origin)
    }], "options":{"modeMask":4,"indexStorageRoot":super::workspace::index_root(root_text).unwrap()}}),
    );
    assert!(
        result["items"].as_array().unwrap().is_empty(),
        "old scope was published after replacement: {result}"
    );
}
