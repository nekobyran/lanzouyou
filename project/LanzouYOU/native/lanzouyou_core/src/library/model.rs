use serde::{Deserialize, Serialize};

fn first_page() -> u32 {
    1
}

fn default_until_last_page() -> bool {
    true
}

fn default_fuzzy_level() -> u8 {
    0
}

fn default_mode_mask() -> u8 {
    MODE_MASK_DIRECTORY
}

/// Search backend bits, matching the Plus `SearchOptions.modeMask` contract.
pub(crate) const MODE_MASK_API: u8 = 1;
pub(crate) const MODE_MASK_DIRECTORY: u8 = 2;
pub(crate) const MODE_MASK_INDEX: u8 = 4;
pub(crate) const MODE_MASK_ALL: u8 = MODE_MASK_API | MODE_MASK_DIRECTORY | MODE_MASK_INDEX;

fn deserialize_fuzzy_level<'de, D>(deserializer: D) -> Result<u8, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let value = u8::deserialize(deserializer)?;
    if value > 3 {
        return Err(serde::de::Error::custom("fuzzyLevel must be within 0..=3"));
    }
    Ok(value)
}

fn deserialize_mode_mask<'de, D>(deserializer: D) -> Result<u8, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let value = u8::deserialize(deserializer)?;
    if !(MODE_MASK_API..=MODE_MASK_ALL).contains(&value) {
        return Err(serde::de::Error::custom("modeMask must be within 1..=7"));
    }
    Ok(value)
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct LibrarySource {
    pub source_id: String,
    #[serde(default)]
    pub title: String,
    pub share_url: String,
    #[serde(default)]
    pub password: String,
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PublicLibrarySource {
    pub source_id: String,
    pub title: String,
    pub share_url: String,
    pub searchable: bool,
    pub kind: LibrarySourceKind,
}

#[derive(Clone, Copy, Debug, Default, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub enum LibrarySourceKind {
    #[default]
    Directory,
    SingleSoftware,
}

#[derive(Clone, Debug, Default, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct LibraryItem {
    #[serde(default, skip_deserializing, skip_serializing_if = "String::is_empty")]
    pub scope_ref: String,
    #[serde(default)]
    pub catalog_node_id: String,
    #[serde(default)]
    pub(crate) catalog_kind: Option<super::catalog::CatalogNodeKind>,
    #[serde(default)]
    pub catalog_identity: String,
    pub source_id: String,
    pub title: String,
    pub url: String,
    #[serde(default)]
    pub share_url: String,
    #[serde(default)]
    pub size: String,
    #[serde(default)]
    pub time: String,
    #[serde(default)]
    pub icon_url: String,
    #[serde(default)]
    pub source: String,
    #[serde(default)]
    pub description: String,
    #[serde(default)]
    pub folder_id: String,
    #[serde(default)]
    pub is_folder: bool,
    /// Marks a project that was answered from the persistent directory index
    /// instead of a fresh network walk. Defaults to `false` for every other
    /// producer.
    #[serde(default)]
    pub indexed: bool,
    /// Author-provided category labels copied from the catalog item. A plain
    /// network directory listing has no author taxonomy and keeps this empty.
    #[serde(default)]
    pub categories: Vec<String>,
    /// Real traversal path built from the folder titles seen during the walk.
    /// Internal only: never parsed from or emitted to the wire, and never
    /// derived from a URL.
    #[serde(skip)]
    pub(crate) path: String,
    /// Real nesting depth from the walk (source root children are depth 0).
    #[serde(skip)]
    pub(crate) depth: u32,
    /// Match rank for this query, used only to merge already-ranked index rows
    /// across sources. `-1` means "unranked" (fresh network results).
    #[serde(skip)]
    pub(crate) rank: i32,
}

impl LibraryItem {
    /// Cross-source merge order for warm index rows: rank first, then real
    /// traversal depth. Ties keep the original (stable) publication order.
    pub(crate) fn sort_key(&self) -> (i32, u32) {
        (self.rank, self.depth)
    }
}

#[derive(Clone, Debug, Default, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct LibraryFolder {
    pub source_id: String,
    pub kind: LibrarySourceKind,
    pub title: String,
    pub publisher: String,
    pub avatar_url: String,
    pub description: String,
    pub save_url: String,
    pub url: String,
    pub folder_id: String,
    pub page: u32,
    pub has_more: bool,
    pub next_page_ready_at_ms: u64,
    pub remote_search: bool,
    pub items: Vec<LibraryItem>,
    #[serde(skip)]
    pub(crate) api_folder_count: usize,
}

#[derive(Clone, Copy, Debug, Default, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub(crate) enum SourceKind {
    #[default]
    All,
    Lanzou,
    Website,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase", default, deny_unknown_fields)]
pub struct LibrarySearchOptions {
    pub(crate) source_kind: SourceKind,
    pub until_last_page: bool,
    pub max_pages: u32,
    pub recursive_folders: bool,
    /// Folder matching strength: 0 exact, 1 light, 2 medium, 3 loose.
    #[serde(
        default = "default_fuzzy_level",
        deserialize_with = "deserialize_fuzzy_level"
    )]
    pub fuzzy_level: u8,
    /// Enabled backends. Bit 1 = API, bit 2 = directory, bit 4 = index.
    #[serde(
        default = "default_mode_mask",
        deserialize_with = "deserialize_mode_mask"
    )]
    pub mode_mask: u8,
    /// Caller supplied directory that holds the persistent search index. An
    /// empty value disables index reads and writes.
    #[serde(default)]
    pub index_storage_root: String,
    /// Retention window for index slots, in days. `0` (and any value below 1)
    /// falls back to the built-in 30 days; retention never disables the index.
    /// Only an empty `indexStorageRoot` turns indexing off.
    #[serde(default = "default_index_retention_days")]
    pub index_retention_days: u32,
}

pub(crate) const DEFAULT_INDEX_RETENTION_DAYS: u32 = 30;

fn default_index_retention_days() -> u32 {
    DEFAULT_INDEX_RETENTION_DAYS
}

impl Default for LibrarySearchOptions {
    fn default() -> Self {
        Self {
            source_kind: SourceKind::All,
            until_last_page: default_until_last_page(),
            max_pages: 0,
            recursive_folders: false,
            fuzzy_level: default_fuzzy_level(),
            mode_mask: default_mode_mask(),
            index_storage_root: String::new(),
            index_retention_days: default_index_retention_days(),
        }
    }
}

impl LibrarySearchOptions {
    pub(crate) fn api_enabled(&self) -> bool {
        self.mode_mask & MODE_MASK_API != 0
    }

    pub(crate) fn directory_enabled(&self) -> bool {
        self.mode_mask & MODE_MASK_DIRECTORY != 0
    }

    pub(crate) fn index_enabled(&self) -> bool {
        self.mode_mask & MODE_MASK_INDEX != 0
    }

    /// Golden Lanzou parity: an explicit caller page limit is a user choice
    /// and is never silently clamped. `0` is the "until last page" sentinel and
    /// stays `0`; unbounded paging terminates through hasMore, empty-page and
    /// repeated-fingerprint progress detection instead of a fixed ceiling.
    pub(crate) fn normalized(self) -> Self {
        self
    }

    /// Golden Lanzou semantics: `maxPages > 0 ? maxPages : (untilLastPage ?
    /// unbounded : 1)`. The unbounded case terminates through hasMore,
    /// empty-page and repeated-fingerprint progress detection instead of a
    /// fixed total page ceiling.
    pub(crate) fn bounded_page_limit(&self) -> Option<u32> {
        if self.max_pages > 0 {
            Some(self.max_pages)
        } else if self.until_last_page {
            None
        } else {
            Some(1)
        }
    }

    pub(crate) fn page_limit(&self) -> u32 {
        self.bounded_page_limit().unwrap_or(u32::MAX)
    }
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct LibrarySourceStatus {
    pub source_id: String,
    pub title: String,
    pub found: usize,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error_code: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

#[derive(Clone, Debug, Default, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct LibrarySearchResult {
    pub items: Vec<LibraryItem>,
    pub sources: Vec<LibrarySourceStatus>,
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct LibraryProbeResult {
    pub source: PublicLibrarySource,
    pub folder: LibraryFolder,
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct LibraryCollectResult {
    pub files: Vec<LibraryItem>,
    pub folders_scanned: usize,
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct LibraryResolved {
    pub url: String,
    pub file_name: String,
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct LibraryDownloadResult {
    pub path: String,
    pub file_name: String,
    pub bytes_written: u64,
}

#[derive(Clone, Debug, Default, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct LibraryDescription {
    pub description: String,
}

#[derive(Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BrowseRequest {
    pub source_id: String,
    pub share_url: String,
    #[serde(default)]
    pub password: String,
    #[serde(default = "first_page")]
    pub page: u32,
    #[serde(default)]
    pub refresh: bool,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_search_options_default_to_directory_only() {
        for options in [
            LibrarySearchOptions::default(),
            serde_json::from_str::<LibrarySearchOptions>(r#"{}"#).unwrap(),
        ] {
            assert_eq!(options.mode_mask, MODE_MASK_DIRECTORY);
            assert!(!options.api_enabled());
            assert!(options.directory_enabled());
            assert!(!options.index_enabled());
        }
    }

    #[test]
    fn test_search_options_preserve_explicit_backend_modes() {
        for mask in [
            MODE_MASK_API,
            MODE_MASK_ALL,
            MODE_MASK_DIRECTORY | MODE_MASK_INDEX,
        ] {
            let options: LibrarySearchOptions =
                serde_json::from_str(&format!(r#"{{"modeMask":{mask}}}"#)).unwrap();
            assert_eq!(options.mode_mask, mask);
            assert_eq!(options.api_enabled(), mask & MODE_MASK_API != 0);
            assert_eq!(options.directory_enabled(), mask & MODE_MASK_DIRECTORY != 0);
            assert_eq!(options.index_enabled(), mask & MODE_MASK_INDEX != 0);
        }
    }

    #[test]
    fn test_search_modes_accept_the_new_wire_fields() {
        let options = serde_json::from_str::<LibrarySearchOptions>(
            r#"{"recursiveFolders":false,"fuzzyLevel":2,"modeMask":5,"untilLastPage":true,"maxPages":2}"#,
        )
        .unwrap();
        assert_eq!(options.fuzzy_level, 2);
        assert_eq!(options.mode_mask, 5);
        assert!(options.api_enabled());
        assert!(!options.directory_enabled());
        assert!(options.index_enabled());
    }

    #[test]
    fn test_search_modes_reject_legacy_wire_fields() {
        for legacy in [
            r#"{"fuzzy":true}"#,
            r#"{"apiOnly":true}"#,
            r#"{"apiSearch":true}"#,
        ] {
            assert!(
                serde_json::from_str::<LibrarySearchOptions>(legacy).is_err(),
                "the native schema must not accept {legacy}"
            );
        }
    }

    #[test]
    fn test_search_modes_reject_out_of_range_fuzzy_and_mask() {
        assert!(serde_json::from_str::<LibrarySearchOptions>(r#"{"fuzzyLevel":4}"#).is_err());
        assert!(serde_json::from_str::<LibrarySearchOptions>(r#"{"modeMask":0}"#).is_err());
        assert!(serde_json::from_str::<LibrarySearchOptions>(r#"{"modeMask":8}"#).is_err());
        assert!(serde_json::from_str::<LibrarySearchOptions>(r#"{"fuzzyLevel":3}"#).is_ok());
        assert!(serde_json::from_str::<LibrarySearchOptions>(r#"{"modeMask":7}"#).is_ok());
    }

    #[test]
    fn test_output_models_never_serialize_source_password() {
        let source: LibrarySource = serde_json::from_str(
            r#"{"sourceId":"one","title":"库","shareUrl":"https://www.lanzoux.com/b1","password":"never-print-me"}"#,
        )
        .unwrap();
        let output = PublicLibrarySource {
            source_id: source.source_id,
            title: source.title,
            share_url: source.share_url,
            searchable: true,
            kind: LibrarySourceKind::Directory,
        };
        let json = serde_json::to_string(&output).unwrap();
        assert!(!json.contains("never-print-me"));
        assert!(!json.to_ascii_lowercase().contains("password"));
    }

    #[test]
    fn test_search_options_defaults_keep_index_authority_off_the_network() {
        let options = LibrarySearchOptions::default();
        assert_eq!(options.fuzzy_level, 0, "exact matching is the default");
        assert!(
            !options.recursive_folders,
            "a default search must not silently walk every child folder"
        );
        assert_eq!(options.mode_mask, MODE_MASK_DIRECTORY);
        assert!(!options.api_enabled());
        assert!(options.directory_enabled());
        assert!(!options.index_enabled());
        assert!(options.index_storage_root.is_empty());
        assert!(options.until_last_page);
        assert_eq!(options.max_pages, 0);
    }

    #[test]
    fn test_search_options_accept_index_storage_root() {
        let options = serde_json::from_str::<LibrarySearchOptions>(
            r#"{"modeMask":1,"indexStorageRoot":"D:\\vibecoding\\index"}"#,
        )
        .unwrap();
        assert_eq!(options.mode_mask, MODE_MASK_API);
        assert_eq!(options.index_storage_root, r"D:\vibecoding\index");
        // The new fields must not disturb the pre-existing defaults.
        assert_eq!(options.fuzzy_level, 0);
        assert!(!options.recursive_folders);
    }

    #[test]
    fn test_search_index_defaults_enable_30_day_retention() {
        let options = LibrarySearchOptions::default();
        assert_eq!(
            options.index_retention_days,
            super::DEFAULT_INDEX_RETENTION_DAYS
        );
        assert_eq!(options.index_retention_days, 30);
        // An explicit `0` must not read as "turn the index off"; the index is
        // disabled only by an empty `indexStorageRoot`.
        let disabled = serde_json::from_str::<LibrarySearchOptions>(
            r#"{"indexStorageRoot":"D:\\idx","indexRetentionDays":0}"#,
        )
        .unwrap();
        assert_eq!(
            disabled.index_retention_days, 0,
            "0 is preserved for the store to normalize to 30"
        );
        let implicit = serde_json::from_str::<LibrarySearchOptions>(r#"{}"#).unwrap();
        assert_eq!(
            implicit.index_retention_days,
            super::DEFAULT_INDEX_RETENTION_DAYS
        );
    }

    #[test]
    fn test_library_item_indexed_flag_defaults_to_false() {
        let item = LibraryItem::default();
        assert!(!item.indexed);
        let parsed: LibraryItem = serde_json::from_str(
            r#"{"sourceId":"s","title":"t","url":"https://www.lanzoux.com/a"}"#,
        )
        .unwrap();
        assert!(!parsed.indexed);
        let indexed: LibraryItem = serde_json::from_str(
            r#"{"sourceId":"s","title":"t","url":"https://www.lanzoux.com/a","indexed":true}"#,
        )
        .unwrap();
        assert!(indexed.indexed);
    }

    #[test]
    fn test_search_options_until_last_page_has_no_fixed_page_cap() {
        // "until last page" must not silently become a fixed 1000-page ceiling;
        // paging terminates through hasMore/progress/repeat detection instead.
        let options = LibrarySearchOptions {
            until_last_page: true,
            max_pages: 0,
            ..Default::default()
        };
        assert_eq!(options.page_limit(), u32::MAX);
        assert_eq!(options.bounded_page_limit(), None);
    }

    #[test]
    fn test_search_options_honor_explicit_caller_page_limit() {
        let options = LibrarySearchOptions {
            until_last_page: true,
            max_pages: 2_000,
            ..Default::default()
        }
        .normalized();
        assert_eq!(options.max_pages, 2_000);
        assert_eq!(options.page_limit(), 2_000);
        assert_eq!(options.bounded_page_limit(), Some(2_000));
    }

    #[test]
    fn test_search_options_single_page_mode_is_exactly_one_page() {
        let options = LibrarySearchOptions {
            until_last_page: false,
            max_pages: 0,
            ..Default::default()
        };
        assert_eq!(options.page_limit(), 1);
        assert_eq!(options.bounded_page_limit(), Some(1));
    }

    #[test]
    fn test_search_options_manual_page_limit_wins_over_until_last_page() {
        // Plus UI: maxPages > 0 is a manual bound and overrides untilLastPage.
        let manual_next = LibrarySearchOptions {
            until_last_page: false,
            max_pages: 5,
            ..Default::default()
        };
        assert_eq!(manual_next.bounded_page_limit(), Some(5));
        let manual_last = LibrarySearchOptions {
            until_last_page: true,
            max_pages: 5,
            ..Default::default()
        };
        assert_eq!(manual_last.bounded_page_limit(), Some(5));
    }

    #[test]
    fn test_search_options_reject_caller_owned_concurrency() {
        let request = r#"{"concurrency":16,"untilLastPage":true,"maxPages":0}"#;
        assert!(serde_json::from_str::<LibrarySearchOptions>(request).is_err());
    }
}
