//! Observable regressions for Plus search modes and cached publication order.

use super::*;
use crate::library::search_index::{IndexEntry, SearchIndexStore};

struct ModeServer {
    origin: String,
    trace: Arc<Mutex<Vec<String>>>,
    stop: Arc<AtomicBool>,
    worker: Option<std::thread::JoinHandle<()>>,
}

impl ModeServer {
    fn start(api_available: bool) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let origin = format!("http://{}", listener.local_addr().unwrap());
        let trace = Arc::new(Mutex::new(Vec::new()));
        let stop = Arc::new(AtomicBool::new(false));
        let worker_trace = trace.clone();
        let worker_stop = stop.clone();
        let worker = std::thread::spawn(move || {
            while !worker_stop.load(Ordering::SeqCst) {
                match listener.accept() {
                    Ok((mut stream, _)) => {
                        // Windows can inherit the listener's nonblocking mode;
                        // request bytes may not have arrived when accept returns.
                        stream.set_nonblocking(false).unwrap();
                        let request = read_mock_request(&mut stream);
                        let first = request.lines().next().unwrap_or_default();
                        assert!(
                            !first.is_empty(),
                            "mock connection closed before its request"
                        );
                        worker_trace.lock().unwrap().push(request.clone());
                        let body = if first.starts_with("GET /source ") {
                            let api = if api_available {
                                "const search={url:'/search/s.php?file=9','sign':'sig','t':token,'uid':'7'};"
                            } else {
                                ""
                            };
                            format!("<title>Source</title><script>var token='x';const files={{url:'/filemoreajax.php?file=9'}};{api}</script>")
                        } else if first.starts_with("POST /filemoreajax.php") {
                            r#"{"zt":1,"text":[{"id":"/directory","name_all":"Tool from directory"}]}"#.to_owned()
                        } else if first.starts_with("POST /search/s.php") {
                            // The server result deliberately does not contain the
                            // query: API results must not use directory filtering.
                            r#"{"zt":1,"total":1,"item":[{"id":"/remote","name_all":"Server result"}]}"#.to_owned()
                        } else {
                            panic!("unexpected mock request: {first}");
                        };
                        write!(stream, "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len()).unwrap();
                    }
                    Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                        std::thread::sleep(Duration::from_millis(1));
                    }
                    Err(error) => panic!("mock listener failed: {error}"),
                }
            }
        });
        Self {
            origin,
            trace,
            stop,
            worker: Some(worker),
        }
    }

    fn policy(&self) -> SecurityPolicy {
        SecurityPolicy::Test {
            origin: self.origin.clone(),
        }
    }

    fn source(&self, id: &str) -> LibrarySource {
        LibrarySource {
            source_id: id.to_owned(),
            title: id.to_owned(),
            share_url: format!("{}/source", self.origin),
            password: String::new(),
        }
    }
}

impl Drop for ModeServer {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        self.worker.take().unwrap().join().unwrap();
    }
}

fn cache_item(source: &LibrarySource, title: &str, url: String, description: &str) -> IndexEntry {
    IndexEntry {
        item: LibraryItem {
            source_id: source.source_id.clone(),
            source: source.title.clone(),
            title: title.to_owned(),
            url,
            description: description.to_owned(),
            ..LibraryItem::default()
        },
        path: title.to_owned(),
        depth: 0,
    }
}

fn store_entries(
    root: &str,
    source: &LibrarySource,
    entries: &[IndexEntry],
    policy: &SecurityPolicy,
) {
    SearchIndexStore::open(root, 30)
        .unwrap()
        .unwrap()
        .store(
            source,
            false,
            true,
            &source.title,
            entries,
            policy,
            search_index::now_ms(),
        )
        .unwrap();
}

#[test]
fn every_search_mode_uses_exactly_its_enabled_backends() {
    for mask in 1..=7 {
        let server = ModeServer::start(true);
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path().to_str().unwrap();
        let source = server.source("mode-source");
        let policy = server.policy();
        store_entries(
            root,
            &source,
            &[cache_item(
                &source,
                "Cached tool",
                format!("{}/cached", server.origin),
                "",
            )],
            &policy,
        );
        let options = LibrarySearchOptions {
            mode_mask: mask,
            index_storage_root: root.to_owned(),
            ..LibrarySearchOptions::default()
        };
        let result = search(
            "tool".to_owned(),
            vec![source],
            options,
            policy,
            Arc::new(RateLimiter::new(Duration::ZERO)),
            None,
        )
        .unwrap();
        let trace = server.trace.lock().unwrap();
        let api_posts = trace
            .iter()
            .filter(|request| request.starts_with("POST /search/s.php"))
            .count();
        let directory_posts = trace
            .iter()
            .filter(|request| request.starts_with("POST /filemoreajax.php"))
            .count();
        assert_eq!(
            api_posts,
            usize::from(mask & 1 != 0),
            "mask={mask}: {trace:?}"
        );
        assert_eq!(
            directory_posts,
            usize::from(mask & 2 != 0 && mask & 4 == 0),
            "mask={mask}, sources={:?}: {trace:?}",
            result.sources
        );
        if mask == 4 || mask == 6 {
            assert!(
                trace.is_empty(),
                "warm cache must answer without network: mask={mask}: {trace:?}"
            );
        }
        assert_eq!(
            result.items.iter().any(|item| item.title == "Cached tool"),
            mask & 4 != 0,
            "mask={mask}"
        );
        assert_eq!(
            result
                .items
                .iter()
                .any(|item| item.title == "Server result"),
            mask & 1 != 0,
            "API must preserve server matches: mask={mask}"
        );
        assert_eq!(
            result
                .items
                .iter()
                .any(|item| item.title == "Tool from directory"),
            mask & 2 != 0 && mask & 4 == 0,
            "mask={mask}"
        );
    }
}

#[test]
fn api_only_unavailable_is_an_explicit_source_failure() {
    let server = ModeServer::start(false);
    let result = search(
        "tool".to_owned(),
        vec![server.source("no-api")],
        LibrarySearchOptions {
            mode_mask: 1,
            ..LibrarySearchOptions::default()
        },
        server.policy(),
        Arc::new(RateLimiter::new(Duration::ZERO)),
        None,
    )
    .unwrap();
    assert!(result.items.is_empty());
    assert_eq!(
        result.sources[0].error_code.as_deref(),
        Some("search_api_unavailable")
    );
    assert!(!server
        .trace
        .lock()
        .unwrap()
        .iter()
        .any(|request| request.starts_with("POST /filemoreajax.php")));
}

#[test]
fn global_cache_rank_and_duplicate_owner_match_incremental_publication() {
    let server = ModeServer::start(true);
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path().to_str().unwrap();
    let sources = [server.source("first"), server.source("second")];
    let policy = server.policy();
    let shared = format!("{}/shared", server.origin);
    store_entries(
        root,
        &sources[0],
        &[
            cache_item(&sources[0], "Other name", shared.clone(), "tool"),
            cache_item(
                &sources[0],
                "Tool tie A",
                format!("{}/tie-a", server.origin),
                "",
            ),
        ],
        &policy,
    );
    store_entries(
        root,
        &sources[1],
        &[
            cache_item(&sources[1], "Tool best", shared, ""),
            cache_item(
                &sources[1],
                "Tool tie B",
                format!("{}/tie-b", server.origin),
                "",
            ),
        ],
        &policy,
    );
    let publisher = Arc::new(IncrementalPublisher::new(policy.clone(), None).unwrap());
    let result = search_inner(
        "tool".to_owned(),
        sources.to_vec(),
        LibrarySearchOptions {
            mode_mask: 4,
            index_storage_root: root.to_owned(),
            ..LibrarySearchOptions::default()
        },
        policy,
        Arc::new(RateLimiter::new(Duration::ZERO)),
        None,
        Some(publisher.clone()),
    )
    .unwrap();
    let published = publisher
        .read(None, 8)
        .unwrap()
        .batches
        .into_iter()
        .flat_map(|batch| batch.items)
        .collect::<Vec<_>>();
    let expected = vec!["Tool tie A", "Tool best", "Tool tie B"];
    assert_eq!(
        result
            .items
            .iter()
            .map(|item| item.title.as_str())
            .collect::<Vec<_>>(),
        expected
    );
    assert_eq!(published, result.items);
    assert_eq!(result.sources[0].found, 1);
    assert_eq!(result.sources[1].found, 2);
    assert!(server.trace.lock().unwrap().is_empty());
}

#[test]
fn a_warm_cache_publication_error_stops_search() {
    let server = ModeServer::start(true);
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path().to_str().unwrap();
    let source = server.source("cached");
    let policy = server.policy();
    store_entries(
        root,
        &source,
        &[cache_item(
            &source,
            "Tool",
            format!("{}/tool", server.origin),
            "",
        )],
        &policy,
    );
    let publisher = Arc::new(
        IncrementalPublisher::new(
            policy.clone(),
            Some(Arc::new(|_| {
                Err(CoreError::new(
                    "fixture_mapping_failed",
                    "Synthetic mapper failure",
                    false,
                ))
            })),
        )
        .unwrap(),
    );
    let error = search_inner(
        "tool".to_owned(),
        vec![source],
        LibrarySearchOptions {
            mode_mask: 4,
            index_storage_root: root.to_owned(),
            ..LibrarySearchOptions::default()
        },
        policy,
        Arc::new(RateLimiter::new(Duration::ZERO)),
        None,
        Some(publisher),
    )
    .expect_err("publication failure must stop the search");
    assert_eq!(error.code, "fixture_mapping_failed");
    assert!(server.trace.lock().unwrap().is_empty());
}

#[test]
fn api_preserves_the_callers_original_query() {
    let server = ModeServer::start(true);
    let query = "  Tool  ";
    search(
        query.to_owned(),
        vec![server.source("raw-query")],
        LibrarySearchOptions {
            mode_mask: 1,
            ..LibrarySearchOptions::default()
        },
        server.policy(),
        Arc::new(RateLimiter::new(Duration::ZERO)),
        None,
    )
    .unwrap();
    let trace = server.trace.lock().unwrap();
    let request = trace
        .iter()
        .find(|request| request.starts_with("POST /search/s.php"))
        .unwrap();
    let body = request.split_once("\r\n\r\n").unwrap().1;
    let form_url = reqwest::Url::parse(&format!("http://localhost/?{body}")).unwrap();
    let fields = form_url
        .query_pairs()
        .collect::<std::collections::HashMap<_, _>>();
    assert_eq!(fields.get("wd").unwrap(), query);
}

#[test]
fn the_public_search_boundary_keeps_java_non_trim_whitespace() {
    let server = ModeServer::start(true);
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path().to_str().unwrap();
    let source = server.source("java-trim");
    let policy = server.policy();
    store_entries(
        root,
        &source,
        &[cache_item(
            &source,
            "Tool",
            format!("{}/tool", server.origin),
            "",
        )],
        &policy,
    );
    let result = search(
        "\u{3000}tool\u{3000}".to_owned(),
        vec![source],
        LibrarySearchOptions {
            mode_mask: 4,
            index_storage_root: root.to_owned(),
            ..LibrarySearchOptions::default()
        },
        policy,
        Arc::new(RateLimiter::new(Duration::ZERO)),
        None,
    )
    .unwrap();
    assert!(
        result.items.is_empty(),
        "level zero must preserve U+3000 in its exact needle"
    );
    assert!(server.trace.lock().unwrap().is_empty());
}

#[test]
fn a_later_sources_cached_row_owns_the_same_url_as_an_earlier_api_result() {
    let server = ModeServer::start(true);
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path().to_str().unwrap();
    let sources = [server.source("api-first"), server.source("cache-second")];
    let policy = server.policy();
    store_entries(
        root,
        &sources[1],
        &[cache_item(
            &sources[1],
            "Cached tool",
            format!("{}/remote", server.origin),
            "",
        )],
        &policy,
    );
    let publisher = Arc::new(IncrementalPublisher::new(policy.clone(), None).unwrap());
    let result = search_inner(
        "tool".to_owned(),
        sources.to_vec(),
        LibrarySearchOptions {
            mode_mask: 5,
            index_storage_root: root.to_owned(),
            ..LibrarySearchOptions::default()
        },
        policy,
        Arc::new(RateLimiter::new(Duration::ZERO)),
        None,
        Some(publisher.clone()),
    )
    .unwrap();
    assert_eq!(result.items.len(), 1);
    assert!(result.items[0].indexed);
    assert_eq!(result.items[0].source_id, "cache-second");
    let published = publisher
        .read(None, 8)
        .unwrap()
        .batches
        .into_iter()
        .flat_map(|batch| batch.items)
        .collect::<Vec<_>>();
    assert_eq!(published, result.items);
    assert_eq!(result.sources[0].found, 0);
    assert_eq!(result.sources[1].found, 1);
}
