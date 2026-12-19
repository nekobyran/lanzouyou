//! Integration regressions for the persistent search index.
//!
//! These live beside `search.rs` instead of inside its unit-test module so the
//! real HTTP mock setup stays readable and `search.rs` keeps one clear entry
//! point. Every test drives the real `search()` entry, so index wiring,
//! network suppression and per-source isolation are covered end to end.

use std::{
    collections::HashSet,
    io::{Read, Write},
    net::TcpListener,
    sync::{
        atomic::{AtomicBool, AtomicUsize, Ordering},
        Arc, Mutex,
    },
    time::{Duration, Instant},
};

use crate::library::{rate_limit::RateLimiter, search_index};

// This suite is nested under the `search::tests` file module, so two hops
// reach the entry point and the item types it re-uses.
use super::super::{search, LibraryItem, LibrarySearchOptions, LibrarySource, SecurityPolicy};

#[test]
fn test_workspace_and_catalog_same_identity_use_separate_index_roots() {
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path().to_str().unwrap();
    let workspace_root = crate::library::workspace::index_root(root).unwrap();
    let policy = SecurityPolicy::Test {
        origin: "http://127.0.0.1:9".into(),
    };
    let source = LibrarySource {
        source_id: "same".into(),
        title: "Library".into(),
        share_url: "http://127.0.0.1:9/source".into(),
        password: String::new(),
    };
    for (path, title) in [
        (root, "needle catalog"),
        (workspace_root.as_str(), "needle workspace"),
    ] {
        let store = search_index::SearchIndexStore::open(path, 30)
            .unwrap()
            .unwrap();
        store
            .store(
                &source,
                false,
                true,
                "Library",
                &[search_index::IndexEntry {
                    item: LibraryItem {
                        source_id: "same".into(),
                        title: title.into(),
                        url: format!("http://127.0.0.1:9/{title}"),
                        ..Default::default()
                    },
                    path: title.into(),
                    depth: 0,
                }],
                &policy,
                search_index::now_ms(),
            )
            .unwrap();
    }
    for (path, expected) in [
        (root, "needle catalog"),
        (workspace_root.as_str(), "needle workspace"),
    ] {
        let result = search(
            "needle".into(),
            vec![source.clone()],
            LibrarySearchOptions {
                mode_mask: 4,
                index_storage_root: path.into(),
                ..Default::default()
            },
            policy.clone(),
            Arc::new(RateLimiter::new(Duration::ZERO)),
            None,
        )
        .unwrap();
        assert_eq!(result.items.len(), 1);
        assert_eq!(result.items[0].title, expected);
        assert_eq!(result.items[0].source_id, "same");
    }
}

#[test]
fn test_subfolder_api_only_reports_unsupported_without_fallback() {
    let origin = "http://127.0.0.1:9";
    let result = search(
        "needle".into(),
        vec![LibrarySource {
            source_id: "same".into(),
            title: "Library".into(),
            share_url: format!("{origin}/source#lanzou-folder=42"),
            password: String::new(),
        }],
        LibrarySearchOptions {
            mode_mask: 1,
            ..Default::default()
        },
        SecurityPolicy::Test {
            origin: origin.into(),
        },
        Arc::new(RateLimiter::new(Duration::ZERO)),
        None,
    )
    .unwrap();
    assert!(result.items.is_empty());
    assert_eq!(
        result.sources[0].error_code.as_deref(),
        Some("search_scope_unsupported")
    );
}

#[test]
fn test_index_search_unions_same_source_folder_scopes_without_root_results() {
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path().to_string_lossy().into_owned();
    let policy = SecurityPolicy::Test {
        origin: "http://127.0.0.1:9999".into(),
    };
    let store = search_index::SearchIndexStore::open(&root, 30)
        .unwrap()
        .unwrap();
    let mut sources = Vec::new();
    for (folder, title) in [
        ("one", "needle one"),
        ("two", "needle two"),
        ("", "needle root"),
    ] {
        let source = LibrarySource {
            source_id: "same".into(),
            title: "Library".into(),
            share_url: if folder.is_empty() {
                "http://127.0.0.1:9999/source".into()
            } else {
                format!("http://127.0.0.1:9999/source#lanzou-folder={folder}")
            },
            password: String::new(),
        };
        let item = LibraryItem {
            source_id: "same".into(),
            title: title.into(),
            url: format!("http://127.0.0.1:9999/{title}"),
            ..LibraryItem::default()
        };
        store
            .store(
                &source,
                false,
                true,
                "Library",
                &[search_index::IndexEntry {
                    item,
                    path: title.into(),
                    depth: 0,
                }],
                &policy,
                search_index::now_ms(),
            )
            .unwrap();
        if !folder.is_empty() {
            sources.push(source);
        }
    }
    let result = search(
        "needle".into(),
        sources,
        LibrarySearchOptions {
            mode_mask: 4,
            index_storage_root: root,
            ..Default::default()
        },
        policy,
        Arc::new(RateLimiter::new(Duration::ZERO)),
        None,
    )
    .unwrap();
    let titles: HashSet<_> = result
        .items
        .iter()
        .map(|item| item.title.as_str())
        .collect();
    assert_eq!(titles, HashSet::from(["needle one", "needle two"]));
    assert!(result.items.iter().all(|item| item.source_id == "same"));
}

fn read_mock_request(stream: &mut std::net::TcpStream) -> String {
    stream
        .set_read_timeout(Some(Duration::from_secs(2)))
        .unwrap();
    stream.set_nonblocking(false).unwrap();
    let mut bytes = Vec::new();
    let mut buffer = [0_u8; 1_024];
    let mut expected = None;
    loop {
        let read = stream.read(&mut buffer).unwrap();
        if read == 0 {
            break;
        }
        bytes.extend_from_slice(&buffer[..read]);
        if let Some(header_end) = bytes.windows(4).position(|part| part == b"\r\n\r\n") {
            let header_len = header_end + 4;
            if expected.is_none() {
                let headers = String::from_utf8_lossy(&bytes[..header_len]);
                let content_length = headers.lines().find_map(|line| {
                    line.to_ascii_lowercase()
                        .strip_prefix("content-length:")
                        .and_then(|value| value.trim().parse::<usize>().ok())
                });
                expected = Some(header_len + content_length.unwrap_or(0));
            }
            if bytes.len() >= expected.unwrap_or(header_len) {
                break;
            }
        }
    }
    String::from_utf8_lossy(&bytes).into_owned()
}

fn write_mock_response(stream: &mut std::net::TcpStream, content_type: &str, body: &str) {
    let response = format!(
        "HTTP/1.1 200 OK\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    stream.write_all(response.as_bytes()).unwrap();
}

#[test]
fn test_subfolder_search_does_not_publish_unscoped_api_results() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    listener.set_nonblocking(true).unwrap();
    let origin = format!("http://{}", listener.local_addr().unwrap());
    let stop = Arc::new(AtomicBool::new(false));
    let server_stop = stop.clone();
    let trace = Arc::new(Mutex::new(Vec::new()));
    let server_trace = trace.clone();
    let server = std::thread::spawn(move || {
        while !server_stop.load(Ordering::SeqCst) {
            match listener.accept() {
                Ok((mut stream, _)) => {
                    let request = read_mock_request(&mut stream);
                    let line = request.lines().next().unwrap_or_default().to_owned();
                    server_trace.lock().unwrap().push(line.clone());
                    let body = if line.starts_with("GET ") {
                        r#"<title>Library</title><script>var token='x';
                        const files={url:'/filemoreajax.php?file=9'};
                        const folders={url:'/foldermoreajax.php?file=9'};
                        const search={url:'/search/s.php?file=9','sign':'sig','t':token,'uid':'7'};</script>"#
                    } else {
                        r#"{"zt":1,"total":1,"item":[{"id":"/outside","name_all":"needle outside"}]}"#
                    };
                    write_mock_response(
                        &mut stream,
                        if line.starts_with("GET ") {
                            "text/html"
                        } else {
                            "application/json"
                        },
                        body,
                    );
                }
                Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                    std::thread::sleep(Duration::from_millis(1))
                }
                Err(error) => panic!("mock listener failed: {error}"),
            }
        }
    });
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path().to_string_lossy().into_owned();
    let policy = SecurityPolicy::Test {
        origin: origin.clone(),
    };
    let root_result = search(
        "needle".into(),
        vec![LibrarySource {
            source_id: "same".into(),
            title: "Library".into(),
            share_url: format!("{origin}/source"),
            password: String::new(),
        }],
        LibrarySearchOptions {
            mode_mask: 1,
            ..Default::default()
        },
        policy.clone(),
        Arc::new(RateLimiter::new(Duration::ZERO)),
        None,
    );
    let root_trace = std::mem::take(&mut *trace.lock().unwrap());
    let source = LibrarySource {
        source_id: "same".into(),
        title: "Library".into(),
        share_url: format!("{origin}/source#lanzou-folder=one"),
        password: String::new(),
    };
    let store = search_index::SearchIndexStore::open(&root, 30)
        .unwrap()
        .unwrap();
    store
        .store(
            &source,
            false,
            true,
            "Library",
            &[search_index::IndexEntry {
                item: LibraryItem {
                    source_id: "same".into(),
                    title: "needle inside".into(),
                    url: format!("{origin}/inside"),
                    ..Default::default()
                },
                path: "needle inside".into(),
                depth: 0,
            }],
            &policy,
            search_index::now_ms(),
        )
        .unwrap();
    let result = search(
        "needle".into(),
        vec![source],
        LibrarySearchOptions {
            mode_mask: 5,
            index_storage_root: root,
            ..Default::default()
        },
        policy,
        Arc::new(RateLimiter::new(Duration::ZERO)),
        None,
    );
    stop.store(true, Ordering::SeqCst);
    server.join().unwrap();
    let root_result = root_result.unwrap();
    assert!(
        root_trace
            .iter()
            .any(|line| line.starts_with("POST /search/s.php")),
        "root API was not called: {root_trace:?}, result: {root_result:?}"
    );
    assert!(root_result
        .items
        .iter()
        .any(|item| item.title == "needle outside"));
    let result = result.unwrap();
    assert_eq!(
        result
            .items
            .iter()
            .map(|item| item.title.as_str())
            .collect::<Vec<_>>(),
        vec!["needle inside"]
    );
    assert!(!trace
        .lock()
        .unwrap()
        .iter()
        .any(|line| line.starts_with("POST /search/s.php")));
}

#[test]
fn test_directory_and_index_modes_never_post_the_source_search_api() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    listener.set_nonblocking(true).unwrap();
    let origin = format!("http://{}", listener.local_addr().unwrap());
    let request_trace = Arc::new(Mutex::new(Vec::new()));
    let server_trace = request_trace.clone();
    let stop = Arc::new(AtomicBool::new(false));
    let server_stop = stop.clone();
    let server = std::thread::spawn(move || {
        let deadline = Instant::now() + Duration::from_secs(20);
        let mut connections = Vec::new();
        while !server_stop.load(Ordering::SeqCst) && Instant::now() < deadline {
            match listener.accept() {
                Ok((stream, _)) => {
                    let connection_trace = server_trace.clone();
                    connections.push(std::thread::spawn(move || {
                        let mut stream = stream;
                        let request = read_mock_request(&mut stream);
                        let first_line = request.lines().next().unwrap_or_default().to_owned();
                        if first_line.is_empty() {
                            return;
                        }
                        connection_trace.lock().unwrap().push(first_line.clone());
                        let body = if first_line.starts_with("GET /source ") {
                            r#"<title>默认库</title><script>var token='x';
                            const files={url:'/filemoreajax.php?file=9'};
                            const search={url:'/search/s.php?file=9','sign':'sig','t':token,'uid':'7'};
                            </script>"#
                                .to_owned()
                        } else if first_line.starts_with("POST /filemoreajax.php") {
                            r#"{"zt":1,"text":[{"id":"real","name_all":"真实文件.apk"}]}"#.to_owned()
                        } else if first_line.starts_with("POST /search/s.php") {
                            r#"{"zt":1,"total":1,"item":[{"id":"/api","name_all":"API命中.apk"}]}"#
                                .to_owned()
                        } else {
                            panic!("unexpected mock request: {first_line}");
                        };
                        write_mock_response(
                            &mut stream,
                            if first_line.starts_with("GET ") {
                                "text/html"
                            } else {
                                "application/json"
                            },
                            &body,
                        );
                    }));
                }
                Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                    std::thread::sleep(Duration::from_millis(1));
                }
                Err(error) => panic!("mock listener failed: {error}"),
            }
        }
        for connection in connections {
            connection.join().unwrap();
        }
    });

    let result = search(
        "真实".to_owned(),
        vec![LibrarySource {
            source_id: "mock".to_owned(),
            title: "默认库".to_owned(),
            share_url: format!("{origin}/source"),
            password: String::new(),
        }],
        LibrarySearchOptions {
            mode_mask: 6,
            ..LibrarySearchOptions::default()
        },
        SecurityPolicy::Test {
            origin: origin.clone(),
        },
        Arc::new(RateLimiter::new(Duration::ZERO)),
        None,
    );
    stop.store(true, Ordering::SeqCst);
    server.join().unwrap();
    let result = result.unwrap();

    let trace = request_trace.lock().unwrap();
    assert!(
        !trace
            .iter()
            .any(|entry| entry.starts_with("POST /search/s.php")),
        "directory/index selection must not spend a source API round trip: {trace:?}"
    );
    drop(trace);
    // The directory walk still ran; only the API result is unreachable.
    assert_eq!(result.items.len(), 1, "{result:?}");
    assert_eq!(result.items[0].title, "真实文件.apk");
    assert!(!result.items[0].indexed);
}

#[test]
fn test_search_reuses_a_warm_source_without_network_and_colds_the_other() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    listener.set_nonblocking(true).unwrap();
    let origin = format!("http://{}", listener.local_addr().unwrap());
    let request_trace = Arc::new(Mutex::new(Vec::new()));
    let server_trace = request_trace.clone();
    let stop = Arc::new(AtomicBool::new(false));
    let server_stop = stop.clone();
    let server = std::thread::spawn(move || {
        let deadline = Instant::now() + Duration::from_secs(20);
        let mut connections = Vec::new();
        while !server_stop.load(Ordering::SeqCst) && Instant::now() < deadline {
            match listener.accept() {
                Ok((stream, _)) => {
                    let connection_trace = server_trace.clone();
                    connections.push(std::thread::spawn(move || {
                        let mut stream = stream;
                        let request = read_mock_request(&mut stream);
                        let first_line = request.lines().next().unwrap_or_default().to_owned();
                        if first_line.is_empty() {
                            return;
                        }
                        connection_trace.lock().unwrap().push(first_line.clone());
                        let body = if first_line.starts_with("GET /cold ") {
                            r#"<title>冷源</title><script>var token='x';const files={url:'/filemoreajax.php?file=9'};</script>"#
                                .to_owned()
                        } else if first_line.starts_with("POST /filemoreajax.php") {
                            r#"{"zt":1,"text":[{"id":"cold","name_all":"冷源命中.apk"}]}"#
                                .to_owned()
                        } else {
                            panic!("warm source must not be requested: {first_line}");
                        };
                        write_mock_response(
                            &mut stream,
                            if first_line.starts_with("GET ") {
                                "text/html"
                            } else {
                                "application/json"
                            },
                            &body,
                        );
                    }));
                }
                Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                    std::thread::sleep(Duration::from_millis(1));
                }
                Err(error) => panic!("mock listener failed: {error}"),
            }
        }
        for connection in connections {
            connection.join().unwrap();
        }
    });

    // Seed a complete slot for the warm source before the search runs.
    let directory = tempfile::tempdir().unwrap();
    let warm = LibrarySource {
        source_id: "warm".to_owned(),
        title: "热源".to_owned(),
        share_url: format!("{origin}/warm"),
        password: String::new(),
    };
    let cold = LibrarySource {
        source_id: "cold".to_owned(),
        title: "冷源".to_owned(),
        share_url: format!("{origin}/cold"),
        password: String::new(),
    };
    let policy = SecurityPolicy::Test {
        origin: origin.clone(),
    };
    let store = search_index::SearchIndexStore::open(&directory.path().to_string_lossy(), 30)
        .unwrap()
        .unwrap();
    store
        .store(
            &warm,
            false,
            true,
            "热源",
            &[search_index::IndexEntry {
                item: LibraryItem {
                    source_id: "warm".to_owned(),
                    title: "热源命中.apk".to_owned(),
                    url: format!("{origin}/warm-file"),
                    share_url: format!("{origin}/warm-file"),
                    ..LibraryItem::default()
                },
                path: "热源命中.apk".to_owned(),
                depth: 0,
            }],
            &policy,
            search_index::now_ms(),
        )
        .unwrap();

    let options = LibrarySearchOptions {
        mode_mask: 6,
        index_storage_root: directory.path().to_string_lossy().into_owned(),
        ..LibrarySearchOptions::default()
    };
    let result = search(
        "命中".to_owned(),
        vec![warm, cold],
        options,
        policy,
        Arc::new(RateLimiter::new(Duration::ZERO)),
        None,
    );
    stop.store(true, Ordering::SeqCst);
    server.join().unwrap();
    let result = result.unwrap();

    let titles = result
        .items
        .iter()
        .map(|item| item.title.as_str())
        .collect::<HashSet<_>>();
    assert_eq!(
        titles,
        HashSet::from(["热源命中.apk", "冷源命中.apk"]),
        "both the warm and cold source must contribute: {titles:?}"
    );
    let warm_item = result
        .items
        .iter()
        .find(|item| item.title == "热源命中.apk")
        .unwrap();
    assert!(warm_item.indexed, "a warm hit must be labelled indexed");
    let cold_item = result
        .items
        .iter()
        .find(|item| item.title == "冷源命中.apk")
        .unwrap();
    assert!(!cold_item.indexed);
    let trace = request_trace.lock().unwrap();
    assert!(
        !trace.iter().any(|entry| entry.contains("/warm")),
        "the warm source must not be touched over the network: {trace:?}"
    );
    assert!(trace.iter().any(|entry| entry.starts_with("GET /cold ")));
}

#[test]
fn test_bounded_scan_never_becomes_a_warm_hit() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    listener.set_nonblocking(true).unwrap();
    let origin = format!("http://{}", listener.local_addr().unwrap());
    let requests = Arc::new(AtomicUsize::new(0));
    let server_requests = requests.clone();
    let stop = Arc::new(AtomicBool::new(false));
    let server_stop = stop.clone();
    let server = std::thread::spawn(move || {
        let deadline = Instant::now() + Duration::from_secs(20);
        let mut connections = Vec::new();
        while !server_stop.load(Ordering::SeqCst) && Instant::now() < deadline {
            match listener.accept() {
                Ok((stream, _)) => {
                    let server_requests = server_requests.clone();
                    connections.push(std::thread::spawn(move || {
                        let mut stream = stream;
                        let request = read_mock_request(&mut stream);
                        let first_line = request.lines().next().unwrap_or_default().to_owned();
                        if first_line.is_empty() {
                            return;
                        }
                        server_requests.fetch_add(1, Ordering::SeqCst);
                        let body = if first_line.starts_with("GET /source ") {
                            r#"<title>有限库</title><script>var token='x';const files={url:'/filemoreajax.php?file=9'};</script>"#
                                .to_owned()
                        } else if first_line.starts_with("POST /filemoreajax.php") {
                            r#"{"zt":1,"text":[{"id":"p","name_all":"部分命中.apk"}]}"#.to_owned()
                        } else {
                            panic!("unexpected mock request: {first_line}");
                        };
                        write_mock_response(
                            &mut stream,
                            if first_line.starts_with("GET ") {
                                "text/html"
                            } else {
                                "application/json"
                            },
                            &body,
                        );
                    }));
                }
                Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                    std::thread::sleep(Duration::from_millis(1));
                }
                Err(error) => panic!("mock listener failed: {error}"),
            }
        }
        for connection in connections {
            connection.join().unwrap();
        }
    });

    let directory = tempfile::tempdir().unwrap();
    let source = LibrarySource {
        source_id: "bounded".to_owned(),
        title: "有限库".to_owned(),
        share_url: format!("{origin}/source"),
        password: String::new(),
    };
    let policy = SecurityPolicy::Test {
        origin: origin.clone(),
    };
    let options = || LibrarySearchOptions {
        mode_mask: 6,
        until_last_page: true,
        max_pages: 1,
        index_storage_root: directory.path().to_string_lossy().into_owned(),
        ..LibrarySearchOptions::default()
    };
    for _ in 0..2 {
        let result = search(
            "命中".to_owned(),
            vec![source.clone()],
            options(),
            policy.clone(),
            Arc::new(RateLimiter::new(Duration::ZERO)),
            None,
        )
        .unwrap();
        assert_eq!(result.items.len(), 1);
        assert!(
            !result.items[0].indexed,
            "a bounded scan must never be served from the index"
        );
    }
    stop.store(true, Ordering::SeqCst);
    server.join().unwrap();
    assert!(
        requests.load(Ordering::SeqCst) >= 2,
        "each bounded search must hit the network again: {}",
        requests.load(Ordering::SeqCst)
    );
}
