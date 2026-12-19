//! Unit tests for the directory traversal helpers now that they live beside
//! `search_directory.rs` instead of inside `search.rs`.

use std::collections::{HashSet, VecDeque};

// Nested under the `search::tests` file module, so two hops reach the helpers
// and item types this suite exercises.
use super::super::{search_directory::enqueue_search_folder, LibraryItem, SecurityPolicy};

#[test]
fn test_enqueue_search_folder_uses_virtual_key_and_rejects_untrusted_url() {
    let mut queue = VecDeque::new();
    let mut keys = HashSet::new();
    let first = LibraryItem {
        url: "https://www.lanzoux.com/b1#lanzou-folder=42&title=one".to_owned(),
        is_folder: true,
        ..LibraryItem::default()
    };
    let duplicate = LibraryItem {
        url: "https://www.lanzoux.com/b1#lanzou-folder=42&title=two".to_owned(),
        is_folder: true,
        ..LibraryItem::default()
    };
    let advertisement = LibraryItem {
        url: "https://evil.example/folder".to_owned(),
        is_folder: true,
        ..LibraryItem::default()
    };

    enqueue_search_folder(
        &mut queue,
        &mut keys,
        first,
        1,
        "one".to_owned(),
        &SecurityPolicy::Production,
    )
    .unwrap();
    enqueue_search_folder(
        &mut queue,
        &mut keys,
        duplicate,
        1,
        "two".to_owned(),
        &SecurityPolicy::Production,
    )
    .unwrap();
    enqueue_search_folder(
        &mut queue,
        &mut keys,
        advertisement,
        1,
        "advertisement".to_owned(),
        &SecurityPolicy::Production,
    )
    .unwrap();

    assert_eq!(queue.len(), 1);
    assert_eq!(keys.len(), 1);
}
