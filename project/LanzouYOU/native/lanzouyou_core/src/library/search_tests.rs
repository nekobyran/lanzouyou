//! Unit tests for the search coordinator.
//!
//! Kept in a real file module so #[path] resolution for the sibling
//! regression suites matches every platform and packaging layout.

#[path = "search_index_tests.rs"]
mod search_index_tests;

#[path = "search_directory_tests.rs"]
mod search_directory_tests;

#[path = "search_alignment_tests.rs"]
mod search_alignment_tests;

#[test]
fn test_generated_search_modes_match_plus_fuzzy_character_policy() {
    let exact = || SearchQuery::new("rust");
    assert!(super::name_matches("Rust Editor", &exact(), 0));
    let subsequence = || SearchQuery::new("rt edit");
    assert!(!super::name_matches("Rust Editor", &subsequence(), 0));
    assert!(super::name_matches("Rust Editor", &subsequence(), 3));
    let spaced = || SearchQuery::new("软 工");
    assert!(super::name_matches("软件工具", &spaced(), 3));
    let missing = || SearchQuery::new("xyz");
    assert!(!super::name_matches("Rust Editor", &missing(), 3));
}
use std::{
    io::{Read, Write},
    net::TcpListener,
    sync::{
        atomic::{AtomicBool, AtomicUsize, Ordering},
        Mutex,
    },
};

use super::*;

#[test]
fn test_search_two_cpu_backlog_explores_wide_with_memory_budget() {
    let mut schedule = SourceSchedule::new(2_016, 96);
    schedule.started_at = Instant::now() - Duration::from_secs(1);
    let target = schedule.planned_active_target_for_processors(2);
    assert!((64..=96).contains(&target), "active sources: {target}");
    schedule.refill_active();
    assert!((64..=96).contains(&schedule.active_sources));
}

#[test]
fn test_search_two_cpu_pressure_never_increases_target_or_exceeds_demand() {
    let mut schedule = SourceSchedule::new(2_016, 96);
    schedule.started_at = Instant::now() - Duration::from_secs(1);
    schedule.completed_sources = 32;
    schedule.completed_phases = 128;
    schedule.directory_successes = 32;
    let healthy = schedule.planned_active_target_for_processors(2);
    schedule.failed_phases = 64;
    let pressured = schedule.planned_active_target_for_processors(2);
    assert!(pressured <= healthy);
    assert!((1..=96).contains(&pressured));

    let small = SourceSchedule::new(3, 96);
    assert!(small.planned_active_target_for_processors(2) <= 3);
}

#[test]
fn test_global_search_executor_caps_workers_and_finishes_thousand_tasks() {
    let executor = GlobalSearchExecutor::new(crate::parallelism::MAX_SEARCH_WORKERS + 31);
    assert_eq!(
        executor.worker_count(),
        crate::parallelism::MAX_SEARCH_WORKERS
    );
    let (sender, receiver) = std::sync::mpsc::channel();
    for id in 0..1000usize {
        let sender = sender.clone();
        executor
            .submit(Box::new(move || sender.send(id).unwrap()))
            .unwrap();
    }
    drop(sender);
    let mut completed = HashSet::new();
    for _ in 0..1000 {
        let id = receiver.recv_timeout(Duration::from_secs(10)).unwrap();
        assert!(completed.insert(id), "task must complete exactly once");
    }
    assert_eq!(completed, (0..1000usize).collect());
    drop(executor);

    let small = GlobalSearchExecutor::new(2);
    assert_eq!(small.worker_count(), 2);
    let (sender, receiver) = std::sync::mpsc::channel();
    for id in 0..4usize {
        let sender = sender.clone();
        small
            .submit(Box::new(move || sender.send(id).unwrap()))
            .unwrap();
    }
    drop(sender);
    let mut completed = HashSet::new();
    for _ in 0..4 {
        assert!(completed.insert(receiver.recv_timeout(Duration::from_secs(10)).unwrap()));
    }
    assert_eq!(completed, (0..4usize).collect());
}

#[test]
fn smart_source_target_responds_to_runtime_health() {
    let capacity = crate::parallelism::network_worker_capacity().max(1);
    let source_count = capacity.saturating_mul(128).max(1_024);
    let mut schedule = SourceSchedule::new(source_count, capacity);
    schedule.started_at = Instant::now() - Duration::from_secs(1);
    schedule.completed_sources = capacity.min(source_count);
    schedule.completed_phases = capacity.saturating_mul(2).max(1);
    schedule.directory_successes = capacity.min(source_count);
    schedule.failed_phases = 0;
    schedule.refresh_active_target();
    let healthy = schedule.target_active_sources;
    assert!((1..=capacity).contains(&healthy));

    schedule.failed_phases = schedule.completed_phases;
    schedule.refresh_active_target();
    let pressured = schedule.target_active_sources;
    assert!((1..=capacity).contains(&pressured));
    assert!(pressured <= healthy);
}

#[test]
fn directory_success_signal_never_reduces_smart_target() {
    let capacity = crate::parallelism::network_worker_capacity().max(1);
    let source_count = capacity.saturating_mul(128).max(1_024);
    let mut schedule = SourceSchedule::new(source_count, capacity);
    schedule.started_at = Instant::now() - Duration::from_secs(1);
    schedule.completed_sources = capacity.min(source_count);
    schedule.completed_phases = capacity.saturating_mul(2).max(1);
    schedule.failed_phases = 0;
    schedule.directory_successes = 0;
    schedule.refresh_active_target();
    let before = schedule.target_active_sources;
    schedule.directory_successes = 1;
    schedule.refresh_active_target();
    assert!(schedule.target_active_sources >= before);
}

fn read_mock_request(stream: &mut std::net::TcpStream) -> String {
    stream
        .set_read_timeout(Some(Duration::from_secs(2)))
        .unwrap();
    let mut bytes = Vec::new();
    let mut buffer = [0_u8; 1_024];
    let mut expected = None;
    loop {
        let read = stream.read(&mut buffer).unwrap_or(0);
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
fn test_search_deduplicates_sources_before_network() {
    let source = LibrarySource {
        source_id: "same".to_owned(),
        title: "x-one".to_owned(),
        share_url: "https://invalid.example/source".to_owned(),
        password: String::new(),
    };
    let result = search(
        "x".to_owned(),
        vec![source.clone(), source],
        LibrarySearchOptions::default(),
        SecurityPolicy::Production,
        Arc::new(RateLimiter::new(Duration::ZERO)),
        None,
    )
    .unwrap();
    assert_eq!(result.sources.len(), 1);
}

fn invalid_sources(count: usize) -> Vec<LibrarySource> {
    (0..count)
        .map(|index| LibrarySource {
            source_id: format!("s{index}"),
            title: format!("源 {index}"),
            share_url: "https://invalid.example/source".to_owned(),
            password: String::new(),
        })
        .collect()
}

#[test]
fn test_search_accepts_current_568_source_catalog_and_deduplicates_with_bounded_workers() {
    let options = LibrarySearchOptions::default();

    let result = search(
        "tool".to_owned(),
        {
            let mut sources = invalid_sources(568);
            sources.push(sources[0].clone());
            sources
        },
        options,
        SecurityPolicy::Production,
        Arc::new(RateLimiter::new(Duration::ZERO)),
        None,
    )
    .unwrap();

    assert_eq!(result.sources.len(), 568);
    assert!(result.sources.iter().all(|status| status.error.is_some()));
}

#[test]
fn test_search_rejects_more_than_4096_sources() {
    let error = search(
        "tool".to_owned(),
        invalid_sources(4_097),
        LibrarySearchOptions::default(),
        SecurityPolicy::Production,
        Arc::new(RateLimiter::new(Duration::ZERO)),
        None,
    )
    .unwrap_err();

    assert_eq!(error.code, "invalid_argument");
    assert_eq!(error.message, "软件源数量必须为 1-4096 个");
}

#[test]
fn test_search_remote_fast_path_always_completes_recursive_directory_tree() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    listener.set_nonblocking(true).unwrap();
    let origin = format!("http://{}", listener.local_addr().unwrap());
    let request_trace = Arc::new(Mutex::new(Vec::new()));
    let server_trace = request_trace.clone();
    let stop_server = Arc::new(AtomicBool::new(false));
    let server_stop = stop_server.clone();
    let server = thread::spawn(move || {
        let deadline = Instant::now() + Duration::from_secs(20);
        let mut connections = Vec::new();
        while !server_stop.load(Ordering::SeqCst) && Instant::now() < deadline {
            let (stream, _) = match listener.accept() {
                Ok(connection) => connection,
                Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                    thread::sleep(Duration::from_millis(1));
                    continue;
                }
                Err(error) => panic!("mock listener failed: {error}"),
            };
            let connection_trace = server_trace.clone();
            connections.push(thread::spawn(move || {
                let mut stream = stream;
                let request = read_mock_request(&mut stream);
                let first_line = request.lines().next().unwrap_or_default();
                if first_line.is_empty() {
                    return;
                }
                connection_trace.lock().unwrap().push(format!(
                    "{first_line}; folder42={}",
                    request.contains("folder_id=42")
                ));
                let body = if first_line.starts_with("GET /source ") {
                    r#"<title>完整软件库</title><script>
                var token='x';
                const files={url:'/filemoreajax.php?file=9'};
                const folders={url:'/foldermoreajax.php?file=9'};
                const search={url:'/search/s.php?file=9','sign':'sig','t':token,'uid':'7'};
                </script>"#
                } else if first_line.starts_with("POST /search/s.php?file=9 ") {
                    assert!(request.contains("pwd=secret"));
                    r#"{"zt":1,"total":1,"item":[{"id":"/same","name_all":"RemoteHit.apk"}]}"#
                } else if first_line.starts_with("POST /foldermoreajax.php?file=9 ") {
                    assert!(request.contains("pwd=secret"));
                    if request.contains("folder_id=42") {
                        r#"{"zt":2}"#
                    } else {
                        r#"{"zt":1,"text":[{"fol_id":"42","name":"子目录"}]}"#
                    }
                } else if first_line.starts_with("POST /filemoreajax.php?file=9 ") {
                    assert!(request.contains("pwd=secret"));
                    if request.contains("folder_id=42") {
                        r#"{"zt":1,"text":[{"id":"nested","name_all":"NestedHit.apk"}]}"#
                    } else {
                        r#"{"zt":1,"text":[{"id":"same","name_all":"RemoteHit.apk"},{"id":"directory","name_all":"DirectoryHit.apk"}]}"#
                    }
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
                    body,
                );
            }));
        }
        for connection in connections {
            connection.join().unwrap();
        }
    });
    let operation = crate::operation::begin(
        Some("search-api-directory-completion-test"),
        crate::operation::OperationKind::LibrarySearch,
    )
    .unwrap()
    .unwrap();
    let result = search(
        "Hit".to_owned(),
        vec![LibrarySource {
            source_id: "mock".to_owned(),
            title: "完整软件库".to_owned(),
            share_url: format!("{origin}/source"),
            password: "secret".to_owned(),
        }],
        LibrarySearchOptions {
            until_last_page: true,
            max_pages: 4,
            recursive_folders: true,
            mode_mask: crate::library::model::MODE_MASK_ALL,
            ..Default::default()
        },
        SecurityPolicy::Test {
            origin: origin.clone(),
        },
        Arc::new(RateLimiter::new(Duration::ZERO)),
        Some(operation.clone()),
    );
    stop_server.store(true, Ordering::SeqCst);
    server.join().unwrap();
    let result = result.unwrap();

    assert_eq!(result.sources.len(), 1);
    let titles = result
        .items
        .iter()
        .map(|item| item.title.as_str())
        .collect::<HashSet<_>>();
    assert_eq!(
        result.sources[0].found,
        3,
        "titles: {titles:?}; status: {}; requests: {:?}",
        serde_json::to_string(&result.sources[0]).unwrap(),
        request_trace.lock().unwrap()
    );
    let trace = request_trace.lock().unwrap();
    assert!(trace
        .iter()
        .any(|entry| entry.starts_with("POST /search/s.php")));
    assert!(trace.iter().any(
        |entry| entry.starts_with("POST /filemoreajax.php") && entry.ends_with("folder42=true")
    ));
    drop(trace);
    assert!(result.sources[0].error.is_none());
    assert_eq!(
        titles,
        HashSet::from(["RemoteHit.apk", "DirectoryHit.apk", "NestedHit.apk"])
    );
    let json = serde_json::to_string(&result).unwrap();
    assert!(!json.contains("secret"));
    assert!(!json.to_ascii_lowercase().contains("password"));
    let status = crate::operation::status("search-api-directory-completion-test").unwrap();
    assert_eq!(status["completedUnits"], 1);
    assert_eq!(status["totalUnits"], 1);
    assert_eq!(status["itemsFound"], 3);
    operation.finish_success();
    crate::operation::forget("search-api-directory-completion-test").unwrap();
}

#[test]
fn test_search_api_keeps_all_server_matches_and_pages_to_the_declared_total() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    listener.set_nonblocking(true).unwrap();
    let origin = format!("http://{}", listener.local_addr().unwrap());
    let request_trace = Arc::new(Mutex::new(Vec::new()));
    let server_trace = request_trace.clone();
    let stop_server = Arc::new(AtomicBool::new(false));
    let server_stop = stop_server.clone();
    let server = thread::spawn(move || {
        let deadline = Instant::now() + Duration::from_secs(20);
        let mut connections = Vec::new();
        while !server_stop.load(Ordering::SeqCst) && Instant::now() < deadline {
            let (stream, _) = match listener.accept() {
                Ok(connection) => connection,
                Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                    thread::sleep(Duration::from_millis(1));
                    continue;
                }
                Err(error) => panic!("mock listener failed: {error}"),
            };
            let connection_trace = server_trace.clone();
            connections.push(thread::spawn(move || {
                let mut stream = stream;
                let request = read_mock_request(&mut stream);
                let first_line = request.lines().next().unwrap_or_default();
                if first_line.is_empty() {
                    return;
                }
                connection_trace.lock().unwrap().push(first_line.to_owned());
                let body = if first_line.starts_with("GET /source ") {
                    r#"<title>分页软件库</title><script>
                var token='x';
                const files={url:'/filemoreajax.php?file=9'};
                const folders={url:'/foldermoreajax.php?file=9'};
                const search={url:'/search/s.php?file=9','sign':'sig','t':token,'uid':'7'};
                </script>"#
                        .to_owned()
                } else if first_line.starts_with("POST /search/s.php?file=9 ") {
                    if request.contains("pg=1") {
                        // API matches are authoritative even when their names
                        // do not contain the query. A total of 51 requires a
                        // second request after this full page of 50 rows.
                        let items = (0..50)
                            .map(|index| {
                                format!(r#"{{"id":"/miss-{index}","name_all":"Other{index}.apk"}}"#)
                            })
                            .collect::<Vec<_>>()
                            .join(",");
                        format!(r#"{{"zt":1,"total":51,"item":[{items}]}}"#)
                    } else {
                        r#"{"zt":1,"total":51,"item":[{"id":"/hit","name_all":"Hit.apk"}]}"#
                            .to_owned()
                    }
                } else if first_line.starts_with("POST /foldermoreajax.php?file=9 ") {
                    r#"{"zt":2}"#.to_owned()
                } else if first_line.starts_with("POST /filemoreajax.php?file=9 ") {
                    r#"{"zt":1,"text":[]}"#.to_owned()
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
        for connection in connections {
            connection.join().unwrap();
        }
    });
    let result = search(
        "Hit".to_owned(),
        vec![LibrarySource {
            source_id: "mock".to_owned(),
            title: "分页软件库".to_owned(),
            share_url: format!("{origin}/source"),
            password: String::new(),
        }],
        LibrarySearchOptions {
            until_last_page: true,
            max_pages: 0,
            mode_mask: crate::library::model::MODE_MASK_ALL,
            ..Default::default()
        },
        SecurityPolicy::Test {
            origin: origin.clone(),
        },
        Arc::new(RateLimiter::new(Duration::ZERO)),
        None,
    );
    stop_server.store(true, Ordering::SeqCst);
    server.join().unwrap();
    let result = result.unwrap();

    assert_eq!(
        result.sources[0].found,
        51,
        "status: {}; requests: {:?}",
        serde_json::to_string(&result.sources[0]).unwrap(),
        request_trace.lock().unwrap()
    );
    assert!(result.sources[0].error.is_none());
    assert_eq!(result.items.len(), 51);
    assert_eq!(result.items[0].title, "Other0.apk");
    assert_eq!(result.items[50].title, "Hit.apk");
    assert_eq!(
        request_trace
            .lock()
            .unwrap()
            .iter()
            .filter(|request| request.starts_with("POST /search/s.php?file=9 "))
            .count(),
        2
    );
}

#[test]
fn test_directory_recovers_one_transient_replayed_page() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    listener.set_nonblocking(true).unwrap();
    let origin = format!("http://{}", listener.local_addr().unwrap());
    let pages = Arc::new(Mutex::new(Vec::<u32>::new()));
    let server_pages = pages.clone();
    let stop = Arc::new(AtomicBool::new(false));
    let server_stop = stop.clone();
    let server = thread::spawn(move || {
        let deadline = Instant::now() + Duration::from_secs(20);
        let mut connections = Vec::new();
        while !server_stop.load(Ordering::SeqCst) && Instant::now() < deadline {
            let (stream, _) = match listener.accept() {
                Ok(connection) => connection,
                Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                    thread::sleep(Duration::from_millis(1));
                    continue;
                }
                Err(error) => panic!("mock listener failed: {error}"),
            };
            let trace = server_pages.clone();
            connections.push(thread::spawn(move || {
                let mut stream = stream;
                let request = read_mock_request(&mut stream);
                let first_line = request.lines().next().unwrap_or_default();
                if first_line.is_empty() {
                    return;
                }
                let body = if first_line.starts_with("GET /source ") {
                    r#"<title>分页搜索库</title><script>var token='x';const files={url:'/filemoreajax.php?file=9'};</script>"#.to_owned()
                } else if first_line.starts_with("POST /filemoreajax.php") {
                    let form = request.split_once("\r\n\r\n").unwrap().1;
                    let page: u32 = form
                        .split('&')
                        .find_map(|field| field.strip_prefix("pg="))
                        .unwrap()
                        .parse()
                        .unwrap();
                    let mut trace = trace.lock().unwrap();
                    let replay = page == 3 && !trace.contains(&3);
                    trace.push(page);
                    drop(trace);
                    if page == 4 {
                        r#"{"zt":2}"#.to_owned()
                    } else {
                        let effective_page = if replay { 2 } else { page };
                        let entries = (0..DIRECTORY_PAGE_SIZE)
                            .map(|index| {
                                let id = (effective_page as usize - 1) * DIRECTORY_PAGE_SIZE + index;
                                format!(r#"{{"id":"file-{id}","name_all":"Hit{id}.apk"}}"#)
                            })
                            .collect::<Vec<_>>()
                            .join(",");
                        format!(r#"{{"zt":1,"text":[{entries}]}}"#)
                    }
                } else {
                    panic!("unexpected mock request: {first_line}");
                };
                write_mock_response(
                    &mut stream,
                    if first_line.starts_with("GET ") { "text/html" } else { "application/json" },
                    &body,
                );
            }));
        }
        for connection in connections {
            connection.join().unwrap();
        }
    });

    let result = search(
        "Hit".to_owned(),
        vec![LibrarySource {
            source_id: "mock".to_owned(),
            title: "分页搜索库".to_owned(),
            share_url: format!("{origin}/source"),
            password: String::new(),
        }],
        LibrarySearchOptions::default(),
        SecurityPolicy::Test { origin },
        Arc::new(RateLimiter::new(Duration::ZERO)),
        None,
    );
    stop.store(true, Ordering::SeqCst);
    server.join().unwrap();
    let result = result.unwrap();
    assert_eq!(result.sources.len(), 1);
    assert!(
        result.sources[0].error_code.is_none(),
        "{:?}",
        result.sources
    );
    assert!(result.sources[0].error.is_none());
    assert_eq!(result.items.len(), 150);
    assert_eq!(
        result
            .items
            .iter()
            .map(|item| &item.url)
            .collect::<HashSet<_>>()
            .len(),
        150
    );
    // Browser confirms an empty end page through its existing alternate route.
    assert_eq!(*pages.lock().unwrap(), vec![1, 2, 3, 3, 4, 4]);
}

#[test]
fn test_search_directory_reports_stalled_page_as_incomplete_error() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    listener.set_nonblocking(true).unwrap();
    let origin = format!("http://{}", listener.local_addr().unwrap());
    let stop_server = Arc::new(AtomicBool::new(false));
    let server_stop = stop_server.clone();
    let server = thread::spawn(move || {
        let deadline = Instant::now() + Duration::from_secs(20);
        let mut connections = Vec::new();
        while !server_stop.load(Ordering::SeqCst) && Instant::now() < deadline {
            let (stream, _) = match listener.accept() {
                Ok(connection) => connection,
                Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                    thread::sleep(Duration::from_millis(1));
                    continue;
                }
                Err(error) => panic!("mock listener failed: {error}"),
            };
            connections.push(thread::spawn(move || {
                let mut stream = stream;
                let request = read_mock_request(&mut stream);
                let first_line = request.lines().next().unwrap_or_default();
                if first_line.is_empty() {
                    return;
                }
                let body = if first_line.starts_with("GET /source ") {
                    // No source-search endpoint: the API phase is a no-op and
                    // the directory phase owns the walk.
                    r#"<title>停滞搜索库</title><script>var token='x';const files={url:'/filemoreajax.php?file=9'};</script>"#.to_owned()
                } else if first_line.starts_with("POST /filemoreajax.php") {
                    // The mirror replays the identical full listing on every
                    // page while still advertising `hasMore`.
                    let items = (0..DIRECTORY_PAGE_SIZE)
                        .map(|index| {
                            format!(r#"{{"id":"file-{index}","name_all":"文件{index}.apk"}}"#)
                        })
                        .collect::<Vec<_>>()
                        .join(",");
                    format!(r#"{{"zt":1,"text":[{items}]}}"#)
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
        for connection in connections {
            connection.join().unwrap();
        }
    });

    let result = search(
        "文件".to_owned(),
        vec![LibrarySource {
            source_id: "mock".to_owned(),
            title: "停滞搜索库".to_owned(),
            share_url: format!("{origin}/source"),
            password: String::new(),
        }],
        LibrarySearchOptions {
            until_last_page: true,
            max_pages: 0,
            ..Default::default()
        },
        SecurityPolicy::Test {
            origin: origin.clone(),
        },
        Arc::new(RateLimiter::new(Duration::ZERO)),
        None,
    );
    stop_server.store(true, Ordering::SeqCst);
    server.join().unwrap();
    let result = result.unwrap();

    assert_eq!(result.sources.len(), 1);
    assert_eq!(
        result.sources[0].error_code.as_deref(),
        Some("remote_error"),
        "{:?}",
        result.sources
    );
    assert_eq!(
        result.sources[0].error.as_deref(),
        Some(super::super::browse::INCOMPLETE_PAGINATION_MESSAGE)
    );
}

#[test]
fn test_title_matches_is_unicode_case_insensitive() {
    let item = LibraryItem {
        title: "Rust工具箱".to_owned(),
        ..LibraryItem::default()
    };
    assert!(name_matches(&item.title, &SearchQuery::new("rust"), 0));
    assert!(!name_matches(&item.title, &SearchQuery::new("flutter"), 0));
}

#[test]
fn test_source_error_with_password_uses_fixed_safe_message() {
    let error = sanitize_search_source_error(
        CoreError::remote("password=secret&amp;secret%3D1", false),
        true,
    );
    assert_eq!(
        error.message,
        super::super::security::ACCESS_CODE_REMOTE_ERROR
    );
}

#[test]
fn test_share_cancelled_source_error_stays_explicit_with_password() {
    let error =
        sanitize_search_source_error(CoreError::new("share_cancelled", "分享已取消", false), true);

    assert_eq!(error.code, "share_cancelled");
    assert_eq!(error.message, "分享已取消");
    assert!(!error.retriable);
}

#[test]
fn test_password_required_source_error_keeps_code_with_safe_message() {
    let error = sanitize_search_source_error(
        CoreError::new(
            "password_required",
            "password=not-serialized is incorrect",
            false,
        ),
        true,
    );
    assert_eq!(error.code, "password_required");
    assert_eq!(
        error.message,
        super::super::security::ACCESS_CODE_REMOTE_ERROR
    );
    assert!(!error.message.contains("not-serialized"));
}

#[test]
fn test_merge_phase_results_preserves_share_cancelled_code_with_password() {
    let source = LibrarySource {
        source_id: "protected".to_owned(),
        title: "受保护源".to_owned(),
        share_url: "https://www.lanzoux.com/protected".to_owned(),
        password: "not-serialized".to_owned(),
    };
    let phase_results = vec![
        SearchPhaseResult {
            source_index: 0,
            phase: SearchPhase::Api,
            source_id: source.source_id.clone(),
            fallback_title: source.title.clone(),
            title: None,
            items: Vec::new(),
            error: Some(CoreError::new("share_cancelled", "分享已取消", false)),
        },
        SearchPhaseResult {
            source_index: 0,
            phase: SearchPhase::Directory,
            source_id: source.source_id.clone(),
            fallback_title: source.title.clone(),
            title: None,
            items: Vec::new(),
            error: Some(CoreError::remote("password=not-serialized", false)),
        },
    ];

    let result = merge_phase_results(
        vec![source.clone()],
        phase_results,
        Vec::new(),
        &SecurityPolicy::Production,
        true,
    )
    .unwrap();
    assert_eq!(
        result.sources[0].error_code.as_deref(),
        Some("share_cancelled")
    );
    assert_eq!(result.sources[0].error.as_deref(), Some("分享已取消"));
    let json = serde_json::to_string(&result).unwrap();
    assert!(!json.contains("not-serialized"));
    assert!(json.contains("share_cancelled"));
}

#[test]
fn test_merge_phase_results_normalizes_virtual_folder_identity() {
    let source = LibrarySource {
        source_id: "folders".to_owned(),
        title: "目录源".to_owned(),
        share_url: "https://www.lanzoux.com/root".to_owned(),
        password: String::new(),
    };
    let phase = |phase, title: &str| SearchPhaseResult {
        source_index: 0,
        phase,
        source_id: source.source_id.clone(),
        fallback_title: source.title.clone(),
        title: Some(source.title.clone()),
        items: vec![LibraryItem {
            source_id: source.source_id.clone(),
            title: title.to_owned(),
            url: format!("https://www.lanzoux.com/root#lanzou-folder=42&title={title}"),
            is_folder: true,
            ..LibraryItem::default()
        }],
        error: None,
    };

    let phase_results = vec![
        phase(SearchPhase::Api, "api-name"),
        phase(SearchPhase::Directory, "directory-name"),
    ];
    let result = merge_phase_results(
        vec![source.clone()],
        phase_results,
        Vec::new(),
        &SecurityPolicy::Production,
        true,
    )
    .unwrap();
    assert_eq!(result.items.len(), 1);
    assert_eq!(result.sources[0].found, 1);
}

#[test]
fn test_ranked_merge_keeps_partial_source_results() {
    let mut ranked = RankedSearchItems::default();
    for item in [
        LibraryItem {
            title: "existing".to_owned(),
            url: "https://www.lanzoux.com/a".to_owned(),
            ..LibraryItem::default()
        },
        LibraryItem {
            title: "duplicate".to_owned(),
            url: "https://www.lanzoux.com/a".to_owned(),
            ..LibraryItem::default()
        },
        LibraryItem {
            title: "partial".to_owned(),
            url: "https://www.lanzoux.com/b".to_owned(),
            ..LibraryItem::default()
        },
    ] {
        ranked.insert(item, &SecurityPolicy::Production).unwrap();
    }
    let output = ranked.finish();
    assert_eq!(output.len(), 2);
    assert_eq!(output[0].title, "existing");
    assert_eq!(output[1].title, "partial");
}

#[test]
fn test_search_updates_progress_after_each_source() {
    let operation = crate::operation::begin(
        Some("search-progress-test"),
        crate::operation::OperationKind::LibrarySearch,
    )
    .unwrap()
    .unwrap();
    let sources = ["one", "two"]
        .into_iter()
        .map(|id| LibrarySource {
            source_id: id.to_owned(),
            title: id.to_owned(),
            share_url: "https://invalid.example/source".to_owned(),
            password: String::new(),
        })
        .collect();

    let result = search(
        "tool".to_owned(),
        sources,
        LibrarySearchOptions::default(),
        SecurityPolicy::Production,
        Arc::new(RateLimiter::new(Duration::ZERO)),
        Some(operation.clone()),
    )
    .unwrap();
    assert_eq!(result.sources.len(), 2);
    let status = crate::operation::status("search-progress-test").unwrap();
    assert_eq!(status["completedUnits"], 2);
    assert_eq!(status["totalUnits"], 2);
    assert_eq!(status["itemsFound"], 0);
    operation.finish_success();
    crate::operation::forget("search-progress-test").unwrap();
}

#[test]
fn test_search_honors_cancellation_before_network() {
    let operation = crate::operation::begin(
        Some("search-cancel-test"),
        crate::operation::OperationKind::LibrarySearch,
    )
    .unwrap()
    .unwrap();
    crate::operation::cancel_with_preserve("search-cancel-test", false).unwrap();
    let source = LibrarySource {
        source_id: "source".to_owned(),
        title: "source".to_owned(),
        share_url: "https://www.lanzoux.com/b1".to_owned(),
        password: "not-exposed".to_owned(),
    };

    let error = search(
        "tool".to_owned(),
        vec![source],
        LibrarySearchOptions::default(),
        SecurityPolicy::Production,
        Arc::new(RateLimiter::new(Duration::ZERO)),
        Some(operation.clone()),
    )
    .unwrap_err();
    assert_eq!(error.code, "cancelled");
    assert_eq!(error.message, "操作已取消");
    operation.finish_result::<()>(&Err(error));
    crate::operation::forget("search-cancel-test").unwrap();
}

fn completed_source(source_id: &str, url: &str) -> SearchOneSuccess {
    (
        source_id.to_owned(),
        source_id.to_owned(),
        vec![LibraryItem {
            source_id: source_id.to_owned(),
            title: source_id.to_owned(),
            url: url.to_owned(),
            ..LibraryItem::default()
        }],
    )
}

#[test]
fn test_concurrent_sources_publish_fast_completion_before_slow_source_finishes() {
    let operation = crate::operation::begin(
        Some("search-mid-batch-progress-test"),
        crate::operation::OperationKind::LibrarySearch,
    )
    .unwrap()
    .unwrap();
    operation.set_total_units(2);
    let (result_sender, result_receiver) = std::sync::mpsc::channel();
    let (fast_sent, fast_observed) = std::sync::mpsc::channel();
    let (release_slow, slow_released) = std::sync::mpsc::channel();

    let slow_sender = result_sender.clone();
    let slow = std::thread::spawn(move || {
        slow_released.recv().unwrap();
        slow_sender
            .send((
                0,
                Ok(completed_source("slow", "https://www.lanzoux.com/slow")),
            ))
            .unwrap();
    });
    let fast = std::thread::spawn(move || {
        result_sender
            .send((
                1,
                Ok(completed_source("fast", "https://www.lanzoux.com/fast")),
            ))
            .unwrap();
        fast_sent.send(()).unwrap();
    });
    let collector_operation = operation.clone();
    let collector = std::thread::spawn(move || {
        let mut progress_urls = HashSet::new();
        collect_search_results(
            result_receiver,
            2,
            Some(&collector_operation),
            &mut progress_urls,
        )
    });

    fast_observed.recv().unwrap();
    let deadline = Instant::now() + Duration::from_secs(2);
    loop {
        let status = crate::operation::status("search-mid-batch-progress-test").unwrap();
        if status["completedUnits"] == 1 {
            assert_eq!(status["totalUnits"], 2);
            assert_eq!(status["itemsFound"], 1);
            break;
        }
        assert!(
            Instant::now() < deadline,
            "fast source progress was not published"
        );
        std::thread::sleep(Duration::from_millis(1));
    }

    release_slow.send(()).unwrap();
    let results = collector.join().unwrap().unwrap();
    assert_eq!(results.len(), 2);
    assert_eq!(results[0].as_ref().unwrap().0, "slow");
    assert_eq!(results[1].as_ref().unwrap().0, "fast");
    fast.join().unwrap();
    slow.join().unwrap();
    operation.finish_success();
    crate::operation::forget("search-mid-batch-progress-test").unwrap();
}

fn scheduled_source(source_id: &str) -> LibrarySource {
    LibrarySource {
        source_id: source_id.to_owned(),
        title: source_id.to_owned(),
        share_url: format!("https://www.lanzoux.com/{source_id}"),
        password: String::new(),
    }
}

fn completed_phase(job: SearchPhaseJob) -> SearchPhaseResult {
    SearchPhaseResult {
        source_index: job.source_index,
        phase: job.phase,
        source_id: job.source.source_id.clone(),
        fallback_title: job.source.title.clone(),
        title: Some(job.source.title),
        items: Vec::new(),
        error: None,
    }
}

#[test]
fn test_phase_scheduler_refills_completed_source_without_batch_barrier() {
    let sources = vec![
        scheduled_source("slow"),
        scheduled_source("fast"),
        scheduled_source("refill"),
    ];
    let (release_slow, slow_release) = std::sync::mpsc::channel();
    let slow_release = Arc::new(Mutex::new(slow_release));
    let (events, observed) = std::sync::mpsc::channel();
    let runner: SearchPhaseRunner = Arc::new(move |job| {
        events.send(job.source.source_id.clone()).unwrap();
        if job.source.source_id == "slow" && job.phase == SearchPhase::Api {
            slow_release.lock().unwrap().recv().unwrap();
        }
        completed_phase(job)
    });
    let coordinator = std::thread::spawn(move || {
        run_search_phase_jobs(&sources, 2, Duration::ZERO, None, runner, |_, _| Ok(()))
    });

    let mut refill_started = false;
    for _ in 0..6 {
        let source_id = observed.recv_timeout(Duration::from_secs(2)).unwrap();
        refill_started |= source_id == "refill";
        if refill_started {
            break;
        }
    }
    assert!(
        refill_started,
        "a completed source must immediately refill its slot"
    );
    release_slow.send(()).unwrap();
    assert_eq!(coordinator.join().unwrap().unwrap().len(), 6);
}

#[test]
fn test_phase_scheduler_is_global_across_concurrent_search_calls() {
    let active = Arc::new(AtomicUsize::new(0));
    let peak = Arc::new(AtomicUsize::new(0));
    let worker_ids = Arc::new(Mutex::new(HashSet::new()));
    let start = Arc::new(std::sync::Barrier::new(3));
    let mut coordinators = Vec::new();
    for invocation in 0..2 {
        let active = active.clone();
        let peak = peak.clone();
        let worker_ids = worker_ids.clone();
        let start = start.clone();
        coordinators.push(std::thread::spawn(move || {
            let sources = (0..32)
                .map(|index| scheduled_source(&format!("{invocation}-{index}")))
                .collect::<Vec<_>>();
            let runner: SearchPhaseRunner = Arc::new(move |job| {
                let now = active.fetch_add(1, Ordering::SeqCst) + 1;
                peak.fetch_max(now, Ordering::SeqCst);
                worker_ids
                    .lock()
                    .unwrap()
                    .insert(format!("{:?}", std::thread::current().id()));
                assert!(std::thread::current()
                    .name()
                    .is_some_and(|name| name.starts_with("lanzou-search-")));
                std::thread::sleep(Duration::from_millis(20));
                active.fetch_sub(1, Ordering::SeqCst);
                completed_phase(job)
            });
            start.wait();
            run_search_phase_jobs(
                &sources,
                sources.len(),
                Duration::ZERO,
                None,
                runner,
                |_, _| Ok(()),
            )
            .unwrap()
        }));
    }
    start.wait();
    for coordinator in coordinators {
        assert_eq!(coordinator.join().unwrap().len(), 64);
    }
    let adaptive_limit = GLOBAL_SEARCH_EXECUTOR.worker_count();
    assert!(peak.load(Ordering::SeqCst) <= adaptive_limit);
    assert!(worker_ids.lock().unwrap().len() <= adaptive_limit);
}

#[test]
fn test_phase_scheduler_runs_authoritative_directory_while_api_is_hanging() {
    let sources = vec![scheduled_source("source")];
    let (release_api, api_release) = std::sync::mpsc::channel();
    let api_release = Arc::new(Mutex::new(api_release));
    let (events, observed) = std::sync::mpsc::channel();
    let runner: SearchPhaseRunner = Arc::new(move |job| {
        match job.phase {
            SearchPhase::Api => {
                events.send("api-start").unwrap();
                api_release.lock().unwrap().recv().unwrap();
            }
            SearchPhase::Directory => events.send("directory-complete").unwrap(),
        }
        completed_phase(job)
    });
    let coordinator = std::thread::spawn(move || {
        run_search_phase_jobs(&sources, 1, Duration::ZERO, None, runner, |_, _| Ok(()))
    });

    let before_release = (0..2)
        .map(|_| observed.recv_timeout(Duration::from_secs(2)).unwrap())
        .collect::<HashSet<_>>();
    assert_eq!(
        before_release,
        HashSet::from(["api-start", "directory-complete"])
    );
    release_api.send(()).unwrap();
    assert_eq!(coordinator.join().unwrap().unwrap().len(), 2);
}

#[test]
fn test_source_rotation_yields_capacity_without_discarding_slow_result() {
    let sources = vec![scheduled_source("slow"), scheduled_source("rotated")];
    let (release_slow, slow_release) = std::sync::mpsc::channel();
    let slow_release = Arc::new(Mutex::new(slow_release));
    let (events, observed) = std::sync::mpsc::channel();
    let runner: SearchPhaseRunner = Arc::new(move |job| {
        events
            .send((job.source.source_id.clone(), job.phase))
            .unwrap();
        if job.source.source_id == "slow" && job.phase == SearchPhase::Api {
            slow_release.lock().unwrap().recv().unwrap();
        }
        completed_phase(job)
    });
    let coordinator = std::thread::spawn(move || {
        run_search_phase_jobs(
            &sources,
            1,
            Duration::from_millis(30),
            None,
            runner,
            |_, _| Ok(()),
        )
    });

    let mut rotated_started = false;
    for _ in 0..4 {
        let (source_id, _) = observed.recv_timeout(Duration::from_secs(2)).unwrap();
        rotated_started |= source_id == "rotated";
        if rotated_started {
            break;
        }
    }
    assert!(
        rotated_started,
        "the next source must start before the slow result arrives"
    );
    release_slow.send(()).unwrap();
    let results = coordinator.join().unwrap().unwrap();
    assert_eq!(results.len(), 4);
    assert_eq!(
        results
            .iter()
            .filter(|result| result.source_id == "slow")
            .count(),
        2
    );
}

#[test]
fn test_phase_scheduler_cancels_while_coordinator_is_waiting() {
    let operation_id = "search-scheduler-wait-cancel-test";
    let operation = crate::operation::begin(
        Some(operation_id),
        crate::operation::OperationKind::LibrarySearch,
    )
    .unwrap()
    .unwrap();
    let worker_operation = operation.clone();
    let scheduler_operation = operation.clone();
    let (started, observed) = std::sync::mpsc::channel();
    let began = Instant::now();
    let phase_runner: SearchPhaseRunner = Arc::new(move |job| {
        started.send(()).unwrap();
        while !worker_operation.is_cancellation_requested() {
            std::thread::sleep(Duration::from_millis(5));
        }
        completed_phase(job)
    });
    let coordinator = std::thread::spawn(move || {
        run_search_phase_jobs(
            &[scheduled_source("blocked")],
            1,
            Duration::ZERO,
            Some(&scheduler_operation),
            phase_runner,
            |_, _| Ok(()),
        )
    });
    observed.recv_timeout(Duration::from_secs(2)).unwrap();
    crate::operation::cancel_with_preserve(operation_id, false).unwrap();
    let error = match coordinator.join().unwrap() {
        Ok(_) => panic!("cancelled scheduling must not complete successfully"),
        Err(error) => error,
    };
    assert_eq!(error.code, "cancelled");
    assert!(began.elapsed() < Duration::from_millis(500));
    operation.finish_result::<()>(&Err(error));
    crate::operation::forget(operation_id).unwrap();
}

#[test]
fn test_paused_scheduler_finishes_admitted_work_but_stops_new_admission() {
    let operation_id = "search-scheduler-pause-admission-test";
    let operation = crate::operation::begin(
        Some(operation_id),
        crate::operation::OperationKind::LibrarySearch,
    )
    .unwrap()
    .unwrap();
    let sources = vec![scheduled_source("first"), scheduled_source("second")];
    let (events, observed) = std::sync::mpsc::channel();
    let (release_api, api_release) = std::sync::mpsc::channel();
    let api_release = Arc::new(Mutex::new(api_release));
    let runner: SearchPhaseRunner = Arc::new(move |job| {
        events
            .send((job.source.source_id.clone(), job.phase))
            .unwrap();
        if job.source.source_id == "first" && job.phase == SearchPhase::Api {
            api_release.lock().unwrap().recv().unwrap();
        }
        completed_phase(job)
    });
    let scheduler_operation = operation.clone();
    let coordinator = std::thread::spawn(move || {
        run_search_phase_jobs(
            &sources,
            1,
            Duration::ZERO,
            Some(&scheduler_operation),
            runner,
            |_, _| Ok(()),
        )
    });

    let first_two = (0..2)
        .map(|_| observed.recv_timeout(Duration::from_secs(2)).unwrap())
        .collect::<Vec<_>>();
    assert!(first_two.iter().all(|(source_id, _)| source_id == "first"));
    operation.pause();
    release_api.send(()).unwrap();
    assert!(observed.recv_timeout(Duration::from_millis(150)).is_err());

    operation.resume();
    let resumed = observed.recv_timeout(Duration::from_secs(2)).unwrap();
    assert_eq!(resumed.0, "second");
    assert_eq!(coordinator.join().unwrap().unwrap().len(), 4);
    operation.finish_success();
    crate::operation::forget(operation_id).unwrap();
}

#[test]
fn test_single_character_search_is_name_only_and_performs_zero_network_requests() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    listener.set_nonblocking(true).unwrap();
    let origin = format!("http://{}", listener.local_addr().unwrap());
    let requests = Arc::new(AtomicUsize::new(0));
    let server_requests = requests.clone();
    let stop = Arc::new(AtomicBool::new(false));
    let server_stop = stop.clone();
    let server = std::thread::spawn(move || {
        let deadline = Instant::now() + Duration::from_secs(2);
        while !server_stop.load(Ordering::SeqCst) && Instant::now() < deadline {
            match listener.accept() {
                Ok((mut stream, _)) => {
                    server_requests.fetch_add(1, Ordering::SeqCst);
                    let _ = read_mock_request(&mut stream);
                    write_mock_response(&mut stream, "text/html", "<title>unexpected</title>");
                }
                Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                    std::thread::sleep(Duration::from_millis(1));
                }
                Err(error) => panic!("mock listener failed: {error}"),
            }
        }
    });

    let result = search(
        "库".to_owned(),
        vec![LibrarySource {
            source_id: "name-only".to_owned(),
            title: "软件库".to_owned(),
            share_url: format!("{origin}/source"),
            password: String::new(),
        }],
        LibrarySearchOptions::default(),
        SecurityPolicy::Test {
            origin: origin.clone(),
        },
        Arc::new(RateLimiter::new(Duration::ZERO)),
        None,
    )
    .unwrap();
    stop.store(true, Ordering::SeqCst);
    server.join().unwrap();

    assert_eq!(requests.load(Ordering::SeqCst), 0);
    assert!(result.items.is_empty());
    assert_eq!(result.sources.len(), 1);
    assert_eq!(result.sources[0].title, "软件库");
}

#[test]
fn test_incremental_start_read_ack_and_forget_have_no_synchronous_fallback() {
    let operation_id = "incremental-primitives-name-only";
    let origin = "http://127.0.0.1:9".to_owned();
    let started = start_incremental_search(
        operation_id,
        "库".to_owned(),
        vec![LibrarySource {
            source_id: "name-only".to_owned(),
            title: "软件库".to_owned(),
            share_url: format!("{origin}/source"),
            password: String::new(),
        }],
        LibrarySearchOptions::default(),
        SecurityPolicy::Test {
            origin: origin.clone(),
        },
        Arc::new(RateLimiter::new(Duration::ZERO)),
        Vec::new(),
        None,
    )
    .unwrap();
    assert_eq!(started.operation_id, operation_id);
    assert_eq!(started.state, SearchJournalState::Running);

    let mut cursor = started.cursor;
    let mut states = Vec::new();
    let mut source_updates = Vec::new();
    let deadline = Instant::now() + Duration::from_secs(2);
    loop {
        let read = read_incremental_search(operation_id, Some(&cursor), None, 8).unwrap();
        for batch in &read.batches {
            assert!(batch.items.len() <= 100);
            if let Some(state) = &batch.state {
                states.push(state.state);
            }
            source_updates.extend(batch.sources.iter().cloned());
        }
        if !read.batches.is_empty() {
            cursor = read.cursor.clone();
        }
        if states.contains(&SearchJournalState::Succeeded) {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "incremental search did not finish"
        );
        std::thread::sleep(Duration::from_millis(1));
    }

    assert_eq!(states.first(), Some(&SearchJournalState::Running));
    assert_eq!(states.last(), Some(&SearchJournalState::Succeeded));
    assert_eq!(source_updates.len(), 1);
    assert_eq!(source_updates[0].source_id, "name-only");
    let acknowledged =
        read_incremental_search(operation_id, Some(&cursor), Some(&cursor), 8).unwrap();
    assert_eq!(acknowledged.acknowledged_cursor, cursor);
    assert!(forget_incremental_search(operation_id).unwrap().forgotten);
}

#[test]
fn test_incremental_pause_resume_cancel_primitives_publish_linear_state_updates() {
    let operation_id = "incremental-control-primitives";
    let operation = crate::operation::begin(
        Some(operation_id),
        crate::operation::OperationKind::LibrarySearch,
    )
    .unwrap()
    .unwrap();
    let publisher = Arc::new(IncrementalPublisher::new(SecurityPolicy::Production, None).unwrap());
    publisher
        .publish_operation(&operation.status(), None)
        .unwrap();
    INCREMENTAL_SEARCHES
        .register(operation.clone(), publisher.clone())
        .unwrap();

    let paused = pause_incremental_search(operation_id).unwrap();
    assert_eq!(paused.operation.state, OperationState::Paused);
    let resumed = resume_incremental_search(operation_id).unwrap();
    assert_eq!(resumed.operation.state, OperationState::Running);
    let cancelling = cancel_incremental_search(operation_id).unwrap();
    assert_eq!(cancelling.operation.state, OperationState::Cancelling);
    assert!(cancelling.operation.revision > resumed.operation.revision);
    operation.finish_success();
    publisher
        .publish_operation(&operation.status(), None)
        .unwrap();

    let read = read_incremental_search(operation_id, None, None, 8).unwrap();
    let states = read
        .batches
        .iter()
        .filter_map(|batch| batch.state.as_ref().map(|state| state.state))
        .collect::<Vec<_>>();
    assert_eq!(
        states,
        vec![
            SearchJournalState::Running,
            SearchJournalState::Paused,
            SearchJournalState::Running,
            SearchJournalState::Cancelling,
            SearchJournalState::Cancelled,
        ]
    );
    let acknowledged =
        read_incremental_search(operation_id, Some(&read.cursor), Some(&read.cursor), 8).unwrap();
    assert_eq!(acknowledged.acknowledged_cursor, read.cursor);
    assert!(forget_incremental_search(operation_id).unwrap().forgotten);
}

#[test]
fn test_incremental_cursor_generation_rejects_stale_cursor_after_id_reuse() {
    let first = IncrementalPublisher::new(SecurityPolicy::Production, None).unwrap();
    let stale_cursor = first.acknowledged_cursor();
    let second = IncrementalPublisher::new(SecurityPolicy::Production, None).unwrap();

    assert_ne!(stale_cursor, second.acknowledged_cursor());
    assert_eq!(
        second.read(Some(&stale_cursor), 1).unwrap_err().code,
        "invalid_argument"
    );
}
