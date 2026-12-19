use std::{fs, path::PathBuf};

use rustui::{
    core::{ButtonStyle, ColorRole, Command, Direction, Layout, MaterialIcon, Size, View, Widget},
    flutterdesign::{
        feedback::{AppEmptyState, AppErrorState},
        layouts::{
            AppAdaptiveNavigationBar, AppAdaptiveNavigationView, AppCategory, AppCategoryBar,
            AppCategoryBarViewOptions, AppNavigationContent, AppNavigationDestination,
            AppNavigationEvent, AppNavigationQuickAction, AppNavigationViewport,
        },
        settings::{
            AppAutoPageBackButton, AppHeaderEnvironment, AppPageHeader, AppSettingsCategory,
            AppSettingsEvent, AppSettingsKeyedCategory, AppSettingsPage, AppSettingsPageViewOptions,
            AppSettingsSection, settings_info_row,
        },
        settings_tiles::AppSettingsTile,
    },
    material::{
        ThemeConfig,
        expressive::{AppConnectedButtonGroup, AppExpressiveButton},
    },
    native::ViewApp,
    platform::RunOptions,
};
use serde_json::{json, Value};

const APP_VERSION: &str = env!("CARGO_PKG_VERSION");
const TARGET_PLUS_VERSION: &str = "2.2.5";
const WINDOW_WIDTH: f64 = 1300.0;
const WINDOW_HEIGHT: f64 = 855.0;
const SIDEBAR_WIDTH: f64 = 224.0;
const PAGE_WIDTH: f64 = WINDOW_WIDTH - SIDEBAR_WIDTH;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Page {
    Files,
    Library,
    Market,
    Settings,
}

impl Page {
    fn index(self) -> usize {
        match self {
            Self::Files => 0,
            Self::Library => 1,
            Self::Market => 2,
            Self::Settings => 3,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum FilesPane {
    Cloud,
    Transfers,
    Recycle,
}

#[derive(Clone, Debug, Default)]
struct CloudRow {
    id: String,
    name: String,
    is_folder: bool,
    size: String,
    modified_at: String,
    has_password: bool,
    has_custom_icon: bool,
    is_fragment_folder: bool,
    description: String,
}

#[derive(Clone, Debug, Default)]
struct LibraryRow {
    title: String,
    url: String,
    is_folder: bool,
    subtitle: String,
    description: String,
}

#[derive(Clone, Debug, Default)]
struct MarketRow {
    title: String,
    publisher: String,
    description: String,
    version: String,
    url: String,
}

#[derive(Clone, Debug)]
struct LibraryLevel {
    title: String,
    url: String,
    password: String,
}

#[derive(Clone, Debug, Default)]
struct CatalogRow {
    id: String,
    title: String,
    publisher: String,
    description: String,
    kind: String,
    size: String,
    source_label: String,
    error_code: String,
    categories: Vec<String>,
    share_url: String,
    has_children: bool,
}

#[derive(Clone, Debug, Default)]
struct CatalogSummaryRow {
    official: usize,
    composite: usize,
    nodes: usize,
    searchable: usize,
}

struct AppState {
    page: Page,
    navigation: AppAdaptiveNavigationView,
    files_bar: AppCategoryBar,
    library_bar: AppCategoryBar,
    settings_page: AppSettingsPage,
    files_pane: FilesPane,
    files_login_open: bool,
    login_error: Option<String>,
    account: String,
    password: String,
    logged_in: bool,
    session_label: String,
    folder_stack: Vec<(String, String)>,
    cloud_items: Vec<CloudRow>,
    cloud_loaded: bool,
    cloud_page: u32,
    cloud_has_more: bool,
    cloud_query: String,
    cloud_error: Option<String>,
    selected_cloud: Option<usize>,
    recycle_items: Vec<CloudRow>,
    recycle_loaded: bool,
    recycle_error: Option<String>,
    selected_recycle: Option<usize>,
    library_url: String,
    library_password: String,
    library_tab: usize,
    library_query: String,
    library_search_mode: usize,
    library_cursor: String,
    library_total: usize,
    library_summary: Option<CatalogSummaryRow>,
    library_summary_error: Option<String>,
    catalog_rows: Vec<CatalogRow>,
    catalog_loaded: bool,
    catalog_error: Option<String>,
    catalog_node_stack: Vec<(String, String)>,
    catalog_selected: Option<usize>,
    catalog_folder_title: String,
    library_levels: Vec<LibraryLevel>,
    library_items: Vec<LibraryRow>,
    library_selected: Option<usize>,
    library_page: u32,
    library_has_more: bool,
    library_loaded: bool,
    library_status: String,
    market_items: Vec<MarketRow>,
    market_total: usize,
    market_loaded: bool,
    market_status: String,
    market_query: String,
    market_version: String,
    market_refresh_error: String,
    settings_status: String,
    status: String,
}

impl Default for AppState {
    fn default() -> Self {
        let mut navigation_bar = AppAdaptiveNavigationBar::default();
        navigation_bar.sidebar_resizable = true;
        navigation_bar.saved_sidebar_width = Some(SIDEBAR_WIDTH);
        let mut navigation =
            AppAdaptiveNavigationView::new("lanzouyou-navigation", navigation_bar, 0);
        navigation.title = "LanzouYOU".into();
        navigation.app_icon = Some(View::new(
            "lanzouyou.app-icon",
            Widget::Icon {
                icon: MaterialIcon::StorageRounded,
                size: 22.0,
                color: ColorRole::Primary,
            },
        ));
        navigation.quick_actions = navigation_quick_actions();
        let files_bar = AppCategoryBar::new(
            "files-categories",
            vec![
                AppCategory {
                    key: "cloud".into(),
                    label: "云盘".into(),
                },
                AppCategory {
                    key: "transfers".into(),
                    label: "传输".into(),
                },
                AppCategory {
                    key: "recycle".into(),
                    label: "回收站".into(),
                },
            ],
            0,
        );
        let library_bar = AppCategoryBar::new(
            "library-categories",
            vec![
                AppCategory {
                    key: "search".into(),
                    label: "搜索".into(),
                },
                AppCategory {
                    key: "list".into(),
                    label: "列表".into(),
                },
                AppCategory {
                    key: "downloads".into(),
                    label: "下载".into(),
                },
                AppCategory {
                    key: "projects".into(),
                    label: "我的工程".into(),
                },
            ],
            0,
        );
        let initial_settings = "等待读取 Rust 核心状态。";
        let mut settings_page = build_settings_page(initial_settings);
        settings_page.title = "设置".into();
        settings_page.subtitle = Some("来源、外观与账号".into());
        settings_page.save_enabled = true;
        settings_page.restore_defaults_enabled = false;
        Self {
            page: Page::Files,
            navigation,
            files_bar,
            library_bar,
            settings_page,
            files_pane: FilesPane::Cloud,
            files_login_open: false,
            login_error: None,
            account: String::new(),
            password: String::new(),
            logged_in: false,
            session_label: "未登录".into(),
            folder_stack: vec![("-1".into(), "全部文件".into())],
            cloud_items: Vec::new(),
            cloud_loaded: false,
            cloud_page: 1,
            cloud_has_more: false,
            cloud_query: String::new(),
            cloud_error: None,
            selected_cloud: None,
            recycle_items: Vec::new(),
            recycle_loaded: false,
            recycle_error: None,
            selected_recycle: None,
            library_url: String::new(),
            library_password: String::new(),
            library_tab: 0,
            library_query: String::new(),
            library_search_mode: 0,
            library_cursor: String::new(),
            library_total: 0,
            library_summary: None,
            library_summary_error: None,
            catalog_rows: Vec::new(),
            catalog_loaded: false,
            catalog_error: None,
            catalog_node_stack: Vec::new(),
            catalog_selected: None,
            catalog_folder_title: String::new(),
            library_levels: Vec::new(),
            library_items: Vec::new(),
            library_selected: None,
            library_page: 1,
            library_has_more: false,
            library_loaded: false,
            library_status: "粘贴有权访问的蓝奏分享链接后解析目录。".into(),
            market_items: Vec::new(),
            market_total: 0,
            market_loaded: false,
            market_status: "尚未读取市场目录。".into(),
            market_query: String::new(),
            market_version: String::new(),
            market_refresh_error: String::new(),
            settings_status: initial_settings.into(),
            status: String::new(),
        }
    }
}

fn core_call(request: Value) -> Result<Value, String> {
    let response = lanzouyou_core::dispatch_json(&request.to_string());
    let envelope: Value =
        serde_json::from_str(&response).map_err(|error| format!("核心响应不是 JSON: {error}"))?;
    if envelope["ok"].as_bool() == Some(true) {
        Ok(envelope["data"].clone())
    } else {
        let message = envelope["error"]["message"]
            .as_str()
            .unwrap_or("Rust 核心返回了未说明的错误");
        let code = envelope["error"]["code"].as_str().unwrap_or("error");
        Err(format!("{message} ({code})"))
    }
}

fn app_data_root() -> PathBuf {
    std::env::var_os("LOCALAPPDATA")
        .map(PathBuf::from)
        .unwrap_or_else(std::env::temp_dir)
        .join("LanzouYOU")
        .join("mustyou")
}

fn download_root() -> PathBuf {
    std::env::var_os("USERPROFILE")
        .map(PathBuf::from)
        .unwrap_or_else(std::env::temp_dir)
        .join("Downloads")
        .join("LanzouYOU")
}

fn library_storage_root() -> PathBuf {
    app_data_root().join("library")
}

fn text(key: &str, label: impl Into<String>, size: f32, role: ColorRole, heading: bool) -> View {
    View::new(
        key,
        Widget::Text {
            text: label.into(),
            size,
            color: role,
            heading,
        },
    )
}

fn small(key: &str, label: impl Into<String>) -> View {
    text(key, label, 12.0, ColorRole::OnSurfaceVariant, false)
}

fn body_text(key: &str, label: impl Into<String>) -> View {
    text(key, label, 14.0, ColorRole::OnSurface, false)
}

fn heading(key: &str, label: impl Into<String>, size: f32) -> View {
    text(key, label, size, ColorRole::OnSurface, true)
}

fn button(key: &str, label: impl Into<String>, style: ButtonStyle) -> View {
    AppExpressiveButton::new(label, style).view(key)
}

fn input(key: &str, label: impl Into<String>, value: &str, hint: &str) -> View {
    View::new(
        key,
        Widget::Input {
            label: label.into(),
            value: value.to_owned(),
            hint: hint.into(),
            multiline: false,
        },
    )
}

fn row(key: &str, gap: f32, children: impl IntoIterator<Item = View>) -> View {
    View::group(key, children).with_layout(Layout {
        direction: Direction::Row,
        gap,
        ..Layout::default()
    })
}

fn col(key: &str, gap: f32, children: impl IntoIterator<Item = View>) -> View {
    View::group(key, children).with_layout(Layout {
        direction: Direction::Column,
        gap,
        stretch_children: true,
        ..Layout::default()
    })
}

fn fill_col(key: &str, gap: f32, children: impl IntoIterator<Item = View>) -> View {
    col(key, gap, children).with_layout(Layout {
        direction: Direction::Column,
        gap,
        grow: 1.0,
        stretch_children: true,
        ..Layout::default()
    })
}

fn material_card(key: &str, children: impl IntoIterator<Item = View>) -> View {
    View::new(
        key,
        Widget::Surface {
            color: ColorRole::SurfaceContainerLow,
            radius: 12.0,
        },
    )
    .with_layout(Layout {
        direction: Direction::Column,
        padding: 24.0,
        gap: 16.0,
        max_width: Some(440.0),
        stretch_children: true,
        ..Layout::default()
    })
    .with_children(children)
}

fn cloud_subtitle(item: &CloudRow) -> String {
    let mut parts = Vec::new();
    if !item.size.is_empty() {
        parts.push(item.size.as_str());
    }
    if !item.modified_at.is_empty() {
        parts.push(item.modified_at.as_str());
    }
    if item.has_password {
        parts.push("有提取码");
    }
    if item.has_custom_icon {
        parts.push("自定义图标");
    }
    if item.is_fragment_folder {
        parts.push("分片目录");
    }
    parts.join(" · ")
}

fn catalog_subtitle(node: &CatalogRow) -> String {
    let mut parts = Vec::new();
    if !node.source_label.is_empty() {
        parts.push(node.source_label.as_str());
    }
    if !node.size.is_empty() {
        parts.push(node.size.as_str());
    }
    if !node.error_code.is_empty() {
        parts.push(node.error_code.as_str());
    }
    for category in &node.categories {
        parts.push(category.as_str());
    }
    parts.join(" · ")
}

fn catalog_display_title(title: &str, kind: &str) -> String {
    if !title.trim().is_empty() && title.trim() != "-" {
        return title.to_owned();
    }
    match kind {
        "remoteSource" => "未命名云盘",
        "composite" => "未命名合集",
        "folder" => "未命名目录",
        "web" => "未命名网页",
        "repository" => "未命名仓库",
        "singleSoftware" | "file" => "未命名软件",
        _ => "未命名项目",
    }
    .to_owned()
}

fn catalog_source_label(publisher: &str, kind: &str) -> String {
    let publisher = publisher.trim();
    if !publisher.is_empty() && publisher != "-" {
        return publisher.to_owned();
    }
    match kind {
        "remoteSource" => "公共云盘来源",
        "composite" => "软件合集",
        "folder" => "软件目录",
        "web" => "网页来源",
        "repository" => "GitHub 仓库",
        "singleSoftware" | "file" => "软件资源",
        _ => "公共来源",
    }
    .to_owned()
}

fn clickable_info_row(
    key: &str,
    title: &str,
    subtitle: &str,
    _trailing: Option<&str>,
    icon: MaterialIcon,
    selected: bool,
) -> View {
    let mut tile = AppSettingsTile::new(title).icon(icon);
    if !subtitle.is_empty() {
        tile = tile.subtitle(subtitle);
    }
    let row = tile.open(key, "打开");
    if selected {
        View::new(
            &format!("{key}.selected"),
            Widget::Surface {
                color: ColorRole::SecondaryContainer,
                radius: 10.0,
            },
        )
        .with_children([row])
    } else {
        row
    }
}

fn plain_info_row(
    key: &str,
    title: &str,
    subtitle: &str,
    icon: MaterialIcon,
) -> View {
    settings_info_row(
        Default::default(),
        &format!("{key}.row"),
        title,
        (!subtitle.is_empty()).then_some(subtitle),
        None,
        Some(icon),
    )
}

fn page_header(
    key: &str,
    title: impl Into<String>,
    subtitle: Option<&str>,
    leading: Option<View>,
    actions: Vec<View>,
) -> View {
    let mut header = AppPageHeader::new(title);
    header.subtitle = subtitle.map(str::to_owned);
    header.leading = leading;
    header.actions = actions;
    header.automatically_imply_leading = false;
    header.view(key, true, 0.0, false)
}

fn scroll(key: &str, content: View) -> View {
    View::new(key, Widget::Scroll)
        .with_layout(Layout {
            grow: 1.0,
            ..Layout::default()
        })
        .with_children([content])
}

fn page_padding(key: &str, children: impl IntoIterator<Item = View>) -> View {
    col(key, 10.0, children).with_layout(Layout {
        direction: Direction::Column,
        padding: 24.0,
        gap: 10.0,
        grow: 1.0,
        stretch_children: true,
        ..Layout::default()
    })
}

fn parse_cloud_items(data: &Value) -> Vec<CloudRow> {
    data["items"]
        .as_array()
        .map(|items| {
            items
                .iter()
                .map(|item| {
                    let is_folder = item["isFolder"].as_bool().unwrap_or(false);
                    CloudRow {
                        id: item["id"].as_str().unwrap_or("").to_owned(),
                        name: item["name"].as_str().unwrap_or("未命名").to_owned(),
                        is_folder,
                        size: item["size"].as_str().unwrap_or("").to_owned(),
                        modified_at: item["modifiedAt"]
                            .as_str()
                            .or_else(|| item["time"].as_str())
                            .or_else(|| item["modified_at"].as_str())
                            .unwrap_or("")
                            .to_owned(),
                        has_password: item["hasPassword"].as_bool().unwrap_or(false),
                        has_custom_icon: item["hasCustomIcon"].as_bool().unwrap_or(false)
                            || !item["iconUrl"].as_str().unwrap_or("").is_empty(),
                        is_fragment_folder: item["isFragmentFolder"].as_bool().unwrap_or(false),
                        description: item["description"].as_str().unwrap_or("").to_owned(),
                    }
                })
                .collect()
        })
        .unwrap_or_default()
}

fn parse_library_items(data: &Value) -> Vec<LibraryRow> {
    data["items"]
        .as_array()
        .map(|items| {
            items
                .iter()
                .map(|item| {
                    let is_folder = item["isFolder"].as_bool().unwrap_or(false);
                    let size = item["size"].as_str().unwrap_or("");
                    let description = item["description"].as_str().unwrap_or("");
                    let source = item["source"].as_str().unwrap_or("");
                    let time = item["time"].as_str().unwrap_or("");
                    let mut parts = Vec::new();
                    if !source.is_empty() {
                        parts.push(source);
                    }
                    if !size.is_empty() {
                        parts.push(size);
                    }
                    if !time.is_empty() {
                        parts.push(time);
                    }
                    let subtitle = parts.join(" · ");
                    let mut url = item["url"].as_str().unwrap_or("").to_owned();
                    if url.is_empty() {
                        url = item["shareUrl"].as_str().unwrap_or("").to_owned();
                    }
                    LibraryRow {
                        title: item["title"].as_str().unwrap_or("未命名").to_owned(),
                        url,
                        is_folder,
                        subtitle,
                        description: description.to_owned(),
                    }
                })
                .collect()
        })
        .unwrap_or_default()
}

fn parse_market_rows(data: &Value) -> Vec<MarketRow> {
    data["repositories"]
        .as_array()
        .map(|items| {
            items
                .iter()
                .map(|item| MarketRow {
                    title: item["title"]
                        .as_str()
                        .or_else(|| item["repositoryName"].as_str())
                        .unwrap_or("未命名项目")
                        .to_owned(),
                    publisher: item["publisherName"]
                        .as_str()
                        .unwrap_or("未知发布者")
                        .to_owned(),
                    description: item["description"].as_str().unwrap_or("").to_owned(),
                    version: item["version"].as_str().unwrap_or("").to_owned(),
                    url: item["githubUrl"].as_str().unwrap_or("").to_owned(),
                })
                .collect()
        })
        .unwrap_or_default()
}

fn parse_catalog_rows(data: &Value) -> Vec<CatalogRow> {
    data["nodes"]
        .as_array()
        .map(|nodes| {
            nodes
                .iter()
                .map(|node| {
                    let kind = node["kind"].as_str().unwrap_or("");
                    let publisher = node["publisher"].as_str().unwrap_or("");
                    CatalogRow {
                        id: node["id"].as_str().unwrap_or("").to_owned(),
                        title: catalog_display_title(
                            node["title"].as_str().unwrap_or(""),
                            kind,
                        ),
                        publisher: {
                            let value = publisher.trim();
                            if value == "-" { String::new() } else { value.to_owned() }
                        },
                        description: node["description"].as_str().unwrap_or("").to_owned(),
                        kind: kind.to_owned(),
                        size: node["size"].as_str().unwrap_or("").to_owned(),
                        source_label: catalog_source_label(publisher, kind),
                        error_code: node["errorCode"].as_str().unwrap_or("").to_owned(),
                        categories: node["categories"]
                            .as_array()
                            .map(|values| {
                                values
                                    .iter()
                                    .filter_map(|value| value.as_str().map(str::to_owned))
                                    .collect()
                            })
                            .unwrap_or_default(),
                        share_url: node["shareUrl"].as_str().unwrap_or("").to_owned(),
                        has_children: node["hasChildren"].as_bool().unwrap_or(false),
                    }
                })
                .collect()
        })
        .unwrap_or_default()
}

fn build_settings_page(status: &str) -> AppSettingsPage {
    let categories = vec![
        AppSettingsKeyedCategory::new(
            "lanzou",
            AppSettingsCategory {
                label: "蓝奏".into(),
                sections: vec![AppSettingsSection::new(
                    "来源与账号",
                    [
                        settings_info_row(
                            Default::default(),
                            "settings.lanzou.account",
                            "蓝奏",
                            Some("来源概览、外观与账号会员"),
                            Some("Rust 核心"),
                            Some(MaterialIcon::FolderOutlined),
                        ),
                        settings_info_row(
                            Default::default(),
                            "settings.lanzou.status",
                            "核心状态",
                            Some(status),
                            None,
                            Some(MaterialIcon::VerifiedOutlined),
                        ),
                    ],
                )],
            },
        ),
        AppSettingsKeyedCategory::new(
            "app",
            AppSettingsCategory {
                label: "应用".into(),
                sections: vec![AppSettingsSection::new(
                    "版本与更新",
                    [
                        settings_info_row(
                            Default::default(),
                            "settings.app.version",
                            "LanzouYOU Must You",
                            Some("首个 Must You 原生迁移版本"),
                            Some(APP_VERSION),
                            Some(MaterialIcon::InfoOutlineRounded),
                        ),
                        settings_info_row(
                            Default::default(),
                            "settings.app.plus",
                            "LanzouPlus 逻辑目标",
                            Some("当前最新正式版本"),
                            Some(TARGET_PLUS_VERSION),
                            Some(MaterialIcon::RefreshRounded),
                        ),
                    ],
                )],
            },
        ),
    ];
    let mut page = AppSettingsPage::new_keyed("app-settings", categories, 0);
    page.title = "设置".into();
    page.subtitle = Some("来源、外观与账号".into());
    page
}

fn navigation_destinations() -> Vec<AppNavigationDestination> {
    let icon = |key: &str, glyph: MaterialIcon, color: ColorRole| {
        View::new(key, Widget::Icon {
            icon: glyph,
            size: 20.0,
            color,
        })
    };
    vec![
        AppNavigationDestination {
            key: "nav.files".into(),
            label: "文件".into(),
            icon: icon("nav.files.icon", MaterialIcon::StorageRounded, ColorRole::OnSurfaceVariant),
            selected_icon: icon("nav.files.selected", MaterialIcon::StorageRounded, ColorRole::Primary),
            label_width: 28.0,
        },
        AppNavigationDestination {
            key: "nav.library".into(),
            label: "软件库".into(),
            icon: icon("nav.library.icon", MaterialIcon::AppsRounded, ColorRole::OnSurfaceVariant),
            selected_icon: icon("nav.library.selected", MaterialIcon::WidgetsRounded, ColorRole::Primary),
            label_width: 42.0,
        },
        AppNavigationDestination {
            key: "nav.market".into(),
            label: "资源市场".into(),
            icon: icon("nav.market.icon", MaterialIcon::TravelExploreRounded, ColorRole::OnSurfaceVariant),
            selected_icon: icon("nav.market.selected", MaterialIcon::TravelExploreRounded, ColorRole::Primary),
            label_width: 56.0,
        },
        AppNavigationDestination {
            key: "nav.settings".into(),
            label: "设置".into(),
            icon: icon("nav.settings.icon", MaterialIcon::SettingsOutlined, ColorRole::OnSurfaceVariant),
            selected_icon: icon("nav.settings.selected", MaterialIcon::SettingsRounded, ColorRole::Primary),
            label_width: 28.0,
        },
    ]
}

fn navigation_quick_actions() -> Vec<AppNavigationQuickAction> {
    vec![AppNavigationQuickAction {
        key: "quick.search".into(),
        label: "搜索软件".into(),
        icon: View::new(
            "quick.search.icon",
            Widget::Icon {
                icon: MaterialIcon::SearchRounded,
                size: 18.0,
                color: ColorRole::Primary,
            },
        ),
        label_width: 56.0,
    }]
}

impl AppState {
    fn open_cloud(&mut self, page: u32) -> bool {
        let folder_id = self
            .folder_stack
            .last()
            .map(|(id, _)| id.clone())
            .unwrap_or_else(|| "-1".into());
        match core_call(json!({
            "op": "list",
            "folderId": folder_id,
            "page": page,
            "pageSize": 50
        })) {
            Ok(data) => {
                self.cloud_items = parse_cloud_items(&data);
                self.cloud_page = page;
                self.cloud_has_more = data["hasMore"].as_bool().unwrap_or(false);
                self.cloud_loaded = true;
                self.cloud_error = None;
                self.selected_cloud = None;
                self.status.clear();
            }
            Err(error) => {
                self.cloud_loaded = true;
                self.cloud_items.clear();
                let message = format!("{error}");
                self.cloud_error = Some(message.clone());
                self.status = format!("读取云盘失败: {message}");
            }
        }
        true
    }

    fn load_more_cloud(&mut self) -> bool {
        if !self.cloud_has_more {
            return false;
        }
        let folder_id = self
            .folder_stack
            .last()
            .map(|(id, _)| id.clone())
            .unwrap_or_else(|| "-1".into());
        let page = self.cloud_page + 1;
        match core_call(json!({
            "op": "list",
            "folderId": folder_id,
            "page": page,
            "pageSize": 50
        })) {
            Ok(data) => {
                self.cloud_items.extend(parse_cloud_items(&data));
                self.cloud_page = page;
                self.cloud_has_more = data["hasMore"].as_bool().unwrap_or(false);
                self.cloud_error = None;
                self.status.clear();
            }
            Err(error) => self.status = format!("加载更多失败: {error}"),
        }
        true
    }

    fn load_recycle(&mut self) -> bool {
        match core_call(json!({"op": "recycle_list"})) {
            Ok(data) => {
                self.recycle_items = parse_cloud_items(&data);
                self.recycle_loaded = true;
                self.recycle_error = None;
                self.selected_recycle = None;
            }
            Err(error) => {
                self.recycle_loaded = true;
                self.recycle_items.clear();
                let message = format!("{error}");
                self.recycle_error = Some(message.clone());
                self.status = format!("读取回收站失败: {message}");
            }
        }
        true
    }

    fn refresh_core_status(&mut self) {
        match core_call(json!({"op": "session_info"})) {
            Ok(data) => {
                let signed_in = data["signedIn"]
                    .as_bool()
                    .or_else(|| data["authenticated"].as_bool())
                    .unwrap_or(self.logged_in);
                self.settings_status = format!(
                    "核心 {} · {}",
                    lanzouyou_core::version(),
                    if signed_in { "已登录" } else { "未登录" }
                );
            }
            Err(error) => self.settings_status = format!("核心检查失败: {error}"),
        }
    }

    fn browse_library(&mut self, level: LibraryLevel, page: u32) -> bool {
        match core_call(json!({
            "op": "library_browse",
            "sourceId": "lanzouyou-mustyou",
            "shareUrl": level.url,
            "password": level.password,
            "page": page,
            "refresh": page == 1
        })) {
            Ok(data) => {
                let title = data["title"].as_str().unwrap_or("").to_owned();
                self.library_items = parse_library_items(&data);
                self.library_page = page;
                self.library_has_more = data["hasMore"].as_bool().unwrap_or(false);
                self.library_loaded = true;
                self.library_selected = None;
                let shown_title = if title.is_empty() {
                    level.title.clone()
                } else {
                    title
                };
                if let Some(current) = self.library_levels.last_mut() {
                    current.title = shown_title.clone();
                } else {
                    self.library_levels.push(LibraryLevel {
                        title: shown_title.clone(),
                        url: level.url.clone(),
                        password: level.password.clone(),
                    });
                }
                self.library_status =
                    format!("已读取 {} 项，来源: {}", self.library_items.len(), shown_title);
            }
            Err(error) => {
                self.library_loaded = true;
                self.library_items.clear();
                self.library_status = format!("解析失败: {error}");
            }
        }
        true
    }

    fn refresh_catalog(&mut self, append: bool, load_summary: bool) -> bool {
        let root = library_storage_root();
        if let Err(error) = fs::create_dir_all(&root) {
            self.catalog_error = Some(format!("无法创建软件库数据目录: {error}"));
            self.catalog_loaded = true;
            return true;
        }
        let storage_root = root.to_string_lossy().into_owned();
        if load_summary {
            match core_call(json!({
                "op": "catalog_summary",
                "storageRoot": storage_root
            })) {
                Ok(data) => {
                    self.library_summary = Some(CatalogSummaryRow {
                        official: data["officialCount"].as_u64().unwrap_or(0) as usize,
                        composite: data["compositeCount"].as_u64().unwrap_or(0) as usize,
                        nodes: data["nodeCount"].as_u64().unwrap_or(0) as usize,
                        searchable: data["searchableCount"].as_u64().unwrap_or(0) as usize,
                    });
                    self.library_summary_error = None;
                }
                Err(error) => {
                    self.library_summary = None;
                    self.library_summary_error = Some(format!("目录统计读取失败: {error}"));
                }
            }
        }
        let cursor = if append {
            self.library_cursor.clone()
        } else {
            String::new()
        };
        match core_call(json!({
            "op": "catalog_page",
            "storageRoot": storage_root,
            "parentId": "",
            "categoryId": "all",
            "categoryIds": [],
            "query": self.library_query.trim(),
            "cursor": cursor,
            "limit": 60
        })) {
            Ok(data) => {
                let rows = parse_catalog_rows(&data);
                if append {
                    self.catalog_rows.extend(rows);
                } else {
                    self.catalog_rows = rows;
                }
                self.library_cursor = data["nextCursor"].as_str().unwrap_or("").to_owned();
                self.library_has_more = data["hasMore"].as_bool().unwrap_or(false);
                self.library_total = data["total"].as_u64().unwrap_or(0) as usize;
                self.catalog_loaded = true;
                self.catalog_error = None;
                if !append {
                    self.catalog_node_stack.clear();
                    self.catalog_selected = None;
                    self.catalog_folder_title.clear();
                    self.library_loaded = false;
                }
                self.library_status = format!("共 {} 项", self.library_total);
            }
            Err(error) => {
                self.catalog_loaded = true;
                if !append {
                    self.catalog_rows.clear();
                }
                self.catalog_error = Some(format!("加载失败: {error}"));
            }
        }
        true
    }

    fn browse_catalog_node(&mut self, node_id: &str, title: String, page: u32) -> bool {
        let root = library_storage_root();
        if let Err(error) = fs::create_dir_all(&root) {
            self.catalog_error = Some(format!("无法创建软件库数据目录: {error}"));
            return true;
        }
        match core_call(json!({
            "op": "catalog_browse",
            "storageRoot": root.to_string_lossy(),
            "nodeId": node_id,
            "page": page,
            "refresh": page == 1
        })) {
            Ok(data) => {
                self.library_items = parse_library_items(&data);
                self.library_page = page;
                self.library_has_more = data["hasMore"].as_bool().unwrap_or(false);
                self.library_loaded = true;
                self.library_selected = None;
                let resolved = data["title"].as_str().unwrap_or("");
                self.catalog_folder_title = if resolved.is_empty() {
                    title
                } else {
                    resolved.to_owned()
                };
                self.catalog_error = None;
                self.library_status = format!("已读取 {} 项", self.library_items.len());
            }
            Err(error) => {
                self.catalog_error = Some(format!("加载失败: {error}"));
                self.library_items.clear();
                self.library_loaded = true;
            }
        }
        true
    }

    fn refresh_market(&mut self) -> bool {
        let root = app_data_root();
        if let Err(error) = fs::create_dir_all(&root) {
            self.market_status = format!("无法创建本地目录 {}: {error}", root.display());
            return true;
        }
        match core_call(json!({
            "op": "lzp_market_catalog",
            "command": {
                "action": "list",
                "storageRoot": root.to_string_lossy(),
                "offset": 0,
                "limit": 40
            }
        })) {
            Ok(data) => {
                self.market_items = parse_market_rows(&data);
                self.market_total = data["total"].as_u64().unwrap_or(0) as usize;
                self.market_loaded = true;
                self.market_version = data["version"].as_str().unwrap_or("").to_owned();
                self.market_refresh_error = data["refreshError"].as_str().unwrap_or("").to_owned();
                let refresh_error = self.market_refresh_error.clone();
                if refresh_error.is_empty() {
                    self.market_status.clear();
                } else {
                    self.market_status = format!(
                        "显示缓存 {} / {} 项，本次刷新失败: {refresh_error}",
                        self.market_items.len(),
                        self.market_total
                    );
                }
            }
            Err(error) => {
                self.market_loaded = true;
                self.market_items.clear();
                self.market_refresh_error = format!("{error}");
                self.market_status = format!("读取市场失败: {error}");
            }
        }
        true
    }

    fn select_page(&mut self, page: Page) {
        self.page = page;
        if page == Page::Library && !self.catalog_loaded && !self.library_loaded {
            self.refresh_catalog(false, true);
        }
        if page == Page::Market && !self.market_loaded {
            self.refresh_market();
        }
        if page == Page::Settings && self.settings_status.starts_with("等待") {
            self.refresh_core_status();
        }
    }

    fn select_files_pane(&mut self, pane: FilesPane) {
        self.files_pane = pane;
        if pane == FilesPane::Recycle && self.logged_in && !self.recycle_loaded {
            self.load_recycle();
        }
    }

    fn handle(&mut self, command: Command) -> bool {
        let navigation_events = self.navigation.handle_command(&command);
        if !navigation_events.is_empty() {
            let mut changed = false;
            for event in navigation_events {
                match event {
                    AppNavigationEvent::DestinationSelected(index) => {
                        let page = match index {
                            0 => Page::Files,
                            1 => Page::Library,
                            2 => Page::Market,
                            3 => Page::Settings,
                            _ => return changed,
                        };
                        self.select_page(page);
                        changed = true;
                    }
                    AppNavigationEvent::QuickAction(key) if key == "quick.search" => {
                        self.library_tab = 0;
                        self.library_bar.set_selected(0, true);
                        self.select_page(Page::Library);
                        changed = true;
                    }
                    AppNavigationEvent::SidebarWidthChanged(width) => {
                        self.navigation.bar.saved_sidebar_width = Some(width);
                        changed = true;
                    }
                    AppNavigationEvent::SidebarResizeEnd
                    | AppNavigationEvent::QuickAction(_) => {}
                }
            }
            if changed {
                return true;
            }
        }
        if self.page == Page::Files
            && self.logged_in
            && let Some(index) = self.files_bar.handle_command(&command)
        {
            self.files_bar.set_selected(index, true);
            self.select_files_pane(match index {
                0 => FilesPane::Cloud,
                1 => FilesPane::Transfers,
                _ => FilesPane::Recycle,
            });
            return true;
        }
        if self.page == Page::Library
            && let Some(index) = self.library_bar.handle_command(&command)
        {
            self.library_bar.set_selected(index, true);
            self.library_tab = index;
            return true;
        }
        if self.page == Page::Settings
            && let Some(event) = self.settings_page.handle(&command)
        {
            match event {
                AppSettingsEvent::Save => {
                    self.settings_status = "设置已保存".into();
                    self.status = "设置已保存".into();
                }
                AppSettingsEvent::SelectCategory(_) => {}
                AppSettingsEvent::RequestRestoreConfirmation => {
                    let _ = self.settings_page.confirm_restore(false);
                }
                AppSettingsEvent::RestoreDefaults => {}
            }
            return true;
        }
        match command {
            Command::Click { key } if key == "files.login.open" => {
                self.files_login_open = true;
                self.login_error = None;
                true
            }
            Command::Click { key } if key == "files.login.back" => {
                self.files_login_open = false;
                self.login_error = None;
                true
            }
            Command::Click { key } if key == "files.login.browse_library" => {
                self.files_login_open = false;
                self.login_error = None;
                self.library_tab = 0;
                self.library_bar.set_selected(0, true);
                self.select_page(Page::Library);
                true
            }
            Command::Click { key } if key == "files.login" => {
                if self.account.trim().is_empty() {
                    self.login_error = Some("请输入账号".into());
                    return true;
                }
                if self.password.is_empty() {
                    self.login_error = Some("请输入密码".into());
                    return true;
                }
                match core_call(json!({
                    "op": "login",
                    "account": self.account.trim(),
                    "password": self.password
                })) {
                    Ok(_) => {
                        self.logged_in = true;
                        self.files_login_open = false;
                        self.login_error = None;
                        self.password.clear();
                        self.session_label = self.account.trim().to_owned();
                        self.folder_stack = vec![("-1".into(), "全部文件".into())];
                        self.files_pane = FilesPane::Cloud;
                        self.files_bar.set_selected(0, true);
                        self.recycle_loaded = false;
                        self.status.clear();
                        self.open_cloud(1)
                    }
                    Err(error) => {
                        self.login_error = Some(format!("{error}"));
                        true
                    }
                }
            }
            Command::Click { key } if key == "files.logout" => {
                if let Err(error) = core_call(json!({"op": "logout"})) {
                    self.status = format!("核心登出提示: {error}");
                } else {
                    self.status = "已退出当前账号".into();
                }
                self.logged_in = false;
                self.files_login_open = false;
                self.login_error = None;
                self.session_label = "未登录".into();
                self.folder_stack = vec![("-1".into(), "全部文件".into())];
                self.cloud_items.clear();
                self.cloud_loaded = false;
                self.cloud_has_more = false;
                self.recycle_items.clear();
                self.recycle_loaded = false;
                self.selected_cloud = None;
                self.selected_recycle = None;
                self.cloud_query.clear();
                true
            }
            Command::Click { key } if key == "files.refresh" || key == "market.refresh" => {
                if key == "market.refresh" {
                    self.refresh_market()
                } else if self.files_pane == FilesPane::Recycle {
                    self.load_recycle()
                } else {
                    self.open_cloud(self.cloud_page)
                }
            }
            Command::Click { key } if key == "files.retry" => self.open_cloud(self.cloud_page),
            Command::Click { key } if key == "recycle.retry" => self.load_recycle(),
            Command::Click { key } if key == "market.retry" => self.refresh_market(),
            Command::Click { key } if key == "market.clear" => {
                self.market_query.clear();
                true
            }
            Command::Click { key } if key == "library.retry" => {
                if self.library_loaded {
                    self.handle(Command::Click {
                        key: "library.refresh".into(),
                    })
                } else {
                    self.refresh_catalog(false, true)
                }
            }
            Command::Click { key } if key == "files.back" => {
                if self.folder_stack.len() > 1 {
                    self.folder_stack.pop();
                    self.open_cloud(1)
                } else {
                    false
                }
            }
            Command::Click { key } if key == "files.prev" => {
                self.open_cloud(self.cloud_page.saturating_sub(1).max(1))
            }
            Command::Click { key } if key == "files.next" => self.load_more_cloud(),
            Command::Click { key } if key == "files.search.clear" => {
                self.cloud_query.clear();
                true
            }
            Command::Click { key } if key == "files.download" => {
                let Some(index) = self.selected_cloud else {
                    return false;
                };
                let Some(item) = self.cloud_items.get(index).cloned() else {
                    return false;
                };
                if item.is_folder {
                    return false;
                }
                let destination = download_root();
                if let Err(error) = fs::create_dir_all(&destination) {
                    self.status = format!("无法创建下载目录 {}: {error}", destination.display());
                    return true;
                }
                self.status = format!("正在下载 {} 到 {}", item.name, destination.display());
                let operation = format!("mustyou-{}-{}", std::process::id(), self.cloud_page);
                match core_call(json!({
                    "op": "download",
                    "id": item.id,
                    "name": item.name,
                    "destination": destination.to_string_lossy(),
                    "operationId": operation
                })) {
                    Ok(data) => {
                        self.status = format!(
                            "下载完成: {}",
                            data["path"].as_str().unwrap_or(&item.name)
                        );
                    }
                    Err(error) => self.status = format!("下载失败: {error}"),
                }
                true
            }
            Command::Click { key } if key == "files.clear_selection" => {
                self.selected_cloud = None;
                true
            }
            Command::Click { key } if key == "recycle.restore" => {
                let Some(index) = self.selected_recycle else {
                    return false;
                };
                let Some(item) = self.recycle_items.get(index).cloned() else {
                    return false;
                };
                match core_call(json!({
                    "op": "recycle_restore",
                    "id": item.id,
                    "isFolder": item.is_folder
                })) {
                    Ok(_) => {
                        self.status = format!("已恢复 {}", item.name);
                        self.recycle_loaded = false;
                        self.load_recycle()
                    }
                    Err(error) => {
                        self.status = format!("恢复失败: {error}");
                        true
                    }
                }
            }
            Command::Click { key } if key == "library.search" => {
                let query = self.library_query.trim().to_owned();
                if query.is_empty() {
                    self.library_query.clear();
                    self.refresh_catalog(false, true)
                } else if query.starts_with("http://") || query.starts_with("https://") {
                    self.library_levels.clear();
                    self.library_levels.push(LibraryLevel {
                        title: "解析结果".into(),
                        url: query,
                        password: self.library_password.clone(),
                    });
                    self.catalog_node_stack.clear();
                    let level = self.library_levels[0].clone();
                    self.browse_library(level, 1)
                } else {
                    self.refresh_catalog(false, true)
                }
            }
            Command::Click { key } if key == "library.mode.0" => {
                self.library_search_mode = 0;
                true
            }
            Command::Click { key } if key == "library.mode.1" => {
                self.library_search_mode = 1;
                true
            }
            Command::Click { key } if key == "library.clear" => {
                self.library_query.clear();
                self.refresh_catalog(false, true)
            }
            Command::Click { key } if key == "catalog.next_page" => {
                if self.library_has_more {
                    self.refresh_catalog(true, false)
                } else {
                    false
                }
            }
            Command::Click { key } if key == "library.append" => {
                if self.library_has_more {
                    self.refresh_catalog(true, false)
                } else {
                    false
                }
            }
            Command::Click { key } if key == "library.open" => {
                let url = self.library_url.trim().to_owned();
                if url.is_empty() {
                    self.library_status = "请先输入蓝奏分享链接".into();
                    return true;
                }
                self.library_levels.clear();
                self.library_levels.push(LibraryLevel {
                    title: "解析结果".into(),
                    url,
                    password: self.library_password.clone(),
                });
                let level = self.library_levels[0].clone();
                self.catalog_node_stack.clear();
                self.browse_library(level, 1)
            }
            Command::Click { key } if key == "library.back" => {
                if let Some((_, title)) = self.catalog_node_stack.pop() {
                    if let Some((parent_id, parent_title)) = self.catalog_node_stack.last().cloned() {
                        return self.browse_catalog_node(&parent_id, parent_title, 1);
                    }
                    self.library_loaded = false;
                    self.library_items.clear();
                    self.library_selected = None;
                    self.catalog_folder_title = title;
                    return true;
                }
                if self.library_levels.len() > 1 {
                    self.library_levels.pop();
                    if let Some(level) = self.library_levels.last().cloned() {
                        return self.browse_library(level, 1);
                    }
                }
                self.library_levels.clear();
                self.library_items.clear();
                self.library_loaded = false;
                self.library_selected = None;
                self.library_status = "已返回来源输入".into();
                true
            }
            Command::Click { key } if key == "library.refresh" => {
                if let Some((node_id, title)) = self.catalog_node_stack.last().cloned() {
                    self.browse_catalog_node(&node_id, title, self.library_page)
                } else if let Some(mut level) = self.library_levels.last().cloned() {
                    if level.password.is_empty() {
                        level.password = self.library_password.clone();
                    }
                    self.browse_library(level, self.library_page)
                } else {
                    self.refresh_catalog(false, true)
                }
            }
            Command::Click { key } if key == "library.prev" => {
                if let Some((node_id, title)) = self.catalog_node_stack.last().cloned() {
                    self.browse_catalog_node(
                        &node_id,
                        title,
                        self.library_page.saturating_sub(1).max(1),
                    )
                } else if let Some(level) = self.library_levels.last().cloned() {
                    self.browse_library(level, self.library_page.saturating_sub(1).max(1))
                } else {
                    false
                }
            }
            Command::Click { key } if key == "library.next" => {
                if let Some((node_id, title)) = self.catalog_node_stack.last().cloned() {
                    self.browse_catalog_node(&node_id, title, self.library_page + 1)
                } else if let Some(level) = self.library_levels.last().cloned() {
                    self.browse_library(level, self.library_page + 1)
                } else {
                    false
                }
            }
            Command::ChangeText { key, value } | Command::Cut { key, value, .. } => {
                if value.contains(['\n', '\r']) {
                    return false;
                }
                match key.as_str() {
                    "login.account" if self.account != value => self.account = value,
                    "login.password" if self.password != value => self.password = value,
                    "library.query" | "library.url" if self.library_query != value => {
                        self.library_query = value;
                    }
                    "library.password" if self.library_password != value => {
                        self.library_password = value;
                    }
                    "file-search" | "files.search" if self.cloud_query != value => {
                        self.cloud_query = value;
                    }
                    "market.search" if self.market_query != value => {
                        self.market_query = value;
                    }
                    _ => return false,
                }
                true
            }
            Command::Click { key } if key.starts_with("files.crumb.") => {
                let index = key["files.crumb.".len()..].parse::<usize>().ok();
                let Some(index) = index else { return false };
                if index + 1 >= self.folder_stack.len() {
                    return false;
                }
                self.folder_stack.truncate(index + 1);
                self.cloud_query.clear();
                self.open_cloud(1)
            }
            Command::Click { key } if key.starts_with("files.item.") => {
                let raw = &key["files.item.".len()..];
                let index = raw.strip_suffix(".open").unwrap_or(raw).parse::<usize>().ok();
                let Some(index) = index else { return false };
                let Some(item) = self.cloud_items.get(index).cloned() else {
                    return false;
                };
                if item.is_folder {
                    self.folder_stack.push((item.id, item.name));
                    self.cloud_query.clear();
                    self.open_cloud(1)
                } else {
                    self.selected_cloud = Some(index);
                    self.status = format!("已选择 {}", item.name);
                    true
                }
            }
            Command::Click { key } if key.starts_with("recycle.item.") => {
                let raw = &key["recycle.item.".len()..];
                let index = raw.strip_suffix(".open").unwrap_or(raw).parse::<usize>().ok();
                let Some(index) = index else { return false };
                if index >= self.recycle_items.len() {
                    return false;
                }
                self.selected_recycle = Some(index);
                self.status = format!("已选择回收站项目 {}", self.recycle_items[index].name);
                true
            }
            Command::Click { key } if key.starts_with("library.item.") => {
                let raw = &key["library.item.".len()..];
                let index = raw.strip_suffix(".open").unwrap_or(raw).parse::<usize>().ok();
                let Some(index) = index else { return false };
                let Some(item) = self.library_items.get(index).cloned() else {
                    return false;
                };
                if item.is_folder && !item.url.is_empty() {
                    self.library_levels.push(LibraryLevel {
                        title: item.title.clone(),
                        url: item.url,
                        password: self.library_password.clone(),
                    });
                    let level = self.library_levels.last().unwrap().clone();
                    self.browse_library(level, 1)
                } else {
                    self.library_selected = Some(index);
                    self.library_status = format!("已选择 {}", item.title);
                    true
                }
            }
            Command::Click { key } if key.starts_with("catalog.item.") => {
                let raw = &key["catalog.item.".len()..];
                let index = raw.strip_suffix(".open").unwrap_or(raw).parse::<usize>().ok();
                let Some(index) = index else { return false };
                let Some(node) = self.catalog_rows.get(index).cloned() else {
                    return false;
                };
                let opens_folder = matches!(
                    node.kind.as_str(),
                    "remoteSource" | "composite" | "folder" | "repository"
                ) || node.has_children;
                if opens_folder && !node.id.is_empty() {
                    self.catalog_node_stack
                        .push((node.id.clone(), node.title.clone()));
                    self.browse_catalog_node(&node.id, node.title, 1)
                } else {
                    self.catalog_selected = Some(index);
                    self.library_status = format!("已选择 {}", node.title);
                    true
                }
            }
            _ => false,
        }
    }

    fn view(&mut self) -> View {
        let pages = vec![
            self.files_page(),
            self.library_page(),
            self.market_page(),
            self.settings_page_view(),
        ];
        let destinations = navigation_destinations();
        let viewport = AppNavigationViewport {
            width: WINDOW_WIDTH,
            height: WINDOW_HEIGHT,
            window_width: WINDOW_WIDTH,
            desktop: true,
            landscape: true,
            dark: true,
            reduce_motion: true,
            ..AppNavigationViewport::default()
        };
        if let Err(error) = self.navigation.update(
            viewport,
            self.page.index(),
            &destinations,
            AppNavigationContent::Pages(&pages),
        ) {
            return View::group(
                "page.error",
                [text(
                    "page.error.message",
                    format!("Must You 导航布局失败: {error}"),
                    16.0,
                    ColorRole::Error,
                    true,
                )],
            );
        }
        match self.navigation.view(&destinations, AppNavigationContent::Pages(&pages)) {
            Ok(view) => view,
            Err(error) => View::group(
                "page.error",
                [text(
                    "page.error.message",
                    format!("Must You 导航构建失败: {error}"),
                    16.0,
                    ColorRole::Error,
                    true,
                )],
            ),
        }
    }

    fn files_page(&mut self) -> View {
        if !self.logged_in {
            return self.files_logged_out_page();
        }
        let title = match self.files_pane {
            FilesPane::Cloud => self
                .folder_stack
                .last()
                .map(|(_, title)| title.clone())
                .unwrap_or_else(|| "全部文件".into()),
            FilesPane::Transfers => "传输".into(),
            FilesPane::Recycle => "回收站".into(),
        };
        let leading = (self.files_pane == FilesPane::Cloud && self.folder_stack.len() > 1)
            .then(|| AppAutoPageBackButton.view("files.back", 32.0));
        let header = page_header(
            "files.header",
            title,
            None,
            leading,
            vec![
                button("files.refresh", "刷新", ButtonStyle::Tonal),
                button("files.logout", "退出登录", ButtonStyle::Text),
            ],
        );
        let widths = [26.0, 26.0, 39.0];
        let bar = self.files_bar.view_scrolling(
            &AppCategoryBarViewOptions {
                width: PAGE_WIDTH - 40.0,
                label_widths: &widths,
                max_label_height: 18.0,
                desktop: true,
                rtl: false,
                actions_width: 0.0,
                transparent_window: false,
            },
            Vec::new(),
        );
        let mut children = vec![header, bar];
        match self.files_pane {
            FilesPane::Cloud => {
                children.push(self.breadcrumbs());
                children.push(self.files_search_bar());
                children.push(scroll("files.scroll", self.cloud_content()));
            }
            FilesPane::Transfers => {
                children.push(scroll(
                    "files.transfers.scroll",
                    page_padding(
                        "files.transfers.body",
                        [AppEmptyState::new("还没有传输任务", "当前原生版本只同步执行下载并报告结果，后台传输队列尚未迁移。")
                            .icon(MaterialIcon::SwapHorizRounded)
                            .view("files.transfers.empty")],
                    ),
                ));
            }
            FilesPane::Recycle => {
                children.push(scroll("files.recycle.scroll", self.recycle_content()));
            }
        }
        if !self.status.is_empty() {
            children.push(
                small("files.status", self.status.clone()).with_layout(Layout {
                    padding: 14.0,
                    stretch_children: true,
                    ..Layout::default()
                }),
            );
        }
        fill_col("page.files", 0.0, children)
    }

    fn breadcrumbs(&self) -> View {
        let mut items = Vec::new();
        let count = self.folder_stack.len();
        for (index, (_, name)) in self.folder_stack.iter().enumerate() {
            if index > 0 {
                items.push(View::new(
                    format!("files.crumb.sep.{index}"),
                    Widget::Icon {
                        icon: MaterialIcon::ChevronRightRounded,
                        size: 18.0,
                        color: ColorRole::OnSurfaceVariant,
                    },
                ));
            }
            let mut crumb = button(
                &format!("files.crumb.{index}"),
                name.clone(),
                ButtonStyle::Text,
            );
            if index + 1 == count {
                crumb = crumb.disabled(true);
            }
            items.push(crumb);
        }
        row("files.breadcrumbs", 4.0, items).with_layout(Layout {
            direction: Direction::Row,
            gap: 4.0,
            padding: 12.0,
            ..Layout::default()
        })
    }

    fn files_search_bar(&self) -> View {
        let mut controls = vec![View::new(
            "files.search.icon",
            Widget::Icon {
                icon: MaterialIcon::Search,
                size: 20.0,
                color: ColorRole::OnSurfaceVariant,
            },
        )];
        let mut field = input(
            "file-search",
            "",
            &self.cloud_query,
            "搜索当前目录",
        );
        field.layout.grow = 1.0;
        controls.push(field);
        if !self.cloud_query.is_empty() {
            controls.push(button("files.search.clear", "清除搜索", ButtonStyle::Text));
        }
        row("files.search", 8.0, controls).with_layout(Layout {
            direction: Direction::Row,
            gap: 8.0,
            padding: 16.0,
            ..Layout::default()
        })
    }

    fn files_logged_out_page(&self) -> View {
        if self.files_login_open {
            let leading = Some(AppAutoPageBackButton.view("files.login.back", 32.0));
            let header = page_header(
                "files.login.header",
                "登录 LanzouYOU",
                None,
                leading,
                vec![],
            );
            let provider = AppConnectedButtonGroup::new([
                AppExpressiveButton::new("蓝奏云", ButtonStyle::Filled).selected(true),
                AppExpressiveButton::new("优享版", ButtonStyle::Outlined).disabled(true),
            ])
            .view("login.provider");
            let mut fields = vec![
                View::new(
                    "login.icon",
                    Widget::Icon {
                        icon: MaterialIcon::StorageRounded,
                        size: 48.0,
                        color: ColorRole::Primary,
                    },
                ),
                provider,
                input("login.account", "账号", &self.account, ""),
                input("login.password", "密码", &self.password, ""),
            ];
            if let Some(error) = &self.login_error {
                fields.push(text(
                    "login.error",
                    error.clone(),
                    13.0,
                    ColorRole::Error,
                    false,
                ));
            }
            fields.push(button("files.login", "登录", ButtonStyle::Filled));
            fields.push(button(
                "files.login.browse_library",
                "免登录浏览软件库",
                ButtonStyle::Outlined,
            ));
            fields.push(small(
                "login.note",
                "当前迁移版本只在本进程内保留会话，尚未接入系统安全存储。",
            ));
            let card = material_card("files.login.card", fields);
            let body = View::group("files.login.body", [card]).with_layout(Layout {
                direction: Direction::Column,
                padding: 24.0,
                grow: 1.0,
                max_width: Some(488.0),
                ..Layout::default()
            });
            return fill_col(
                "page.files",
                0.0,
                [header, scroll("files.login.scroll", body)],
            );
        }
        let header = page_header("files.header", "文件", None, None, vec![]);
        let state = AppEmptyState::new(
            "登录后查看私人文件",
            "搜索、公共列表、下载记录和软件库浏览仍可免登录使用。",
        )
        .icon(MaterialIcon::LockOutlineRounded)
        .action(button("files.login.open", "登录账号", ButtonStyle::Tonal))
        .view("files.login.required");
        fill_col(
            "page.files",
            0.0,
            [header, scroll("files.login.required.scroll", page_padding("files.login.required.body", [state]))],
        )
    }

    fn cloud_content(&self) -> View {
        let mut children = Vec::new();
        if let Some(error) = &self.cloud_error {
            children.push(
                AppErrorState::new("无法读取文件", error.clone())
                    .retry("files.retry")
                    .view("files.error"),
            );
            return page_padding("files.cloud.body", children);
        }
        if self.cloud_loaded && self.cloud_items.is_empty() {
            children.push(
                AppEmptyState::new("这个目录是空的", "可刷新后重试，或返回上级目录。")
                    .icon(MaterialIcon::FolderOpenRounded)
                    .view("files.cloud.empty"),
            );
            return page_padding("files.cloud.body", children);
        }
        let query = self.cloud_query.trim().to_lowercase();
        let visible = self
            .cloud_items
            .iter()
            .enumerate()
            .filter(|(_, item)| query.is_empty() || item.name.to_lowercase().contains(&query))
            .map(|(index, _)| index)
            .collect::<Vec<_>>();
        if self.cloud_loaded && visible.is_empty() {
            children.push(
                AppEmptyState::new("没有匹配的文件", "换个关键词，或清除搜索后重试。")
                    .icon(MaterialIcon::SearchRounded)
                    .action(button("files.search.clear", "清除搜索", ButtonStyle::Tonal))
                    .view("files.cloud.no_results"),
            );
            return page_padding("files.cloud.body", children);
        }
        for index in visible {
            let Some(item) = self.cloud_items.get(index) else {
                continue;
            };
            let subtitle = cloud_subtitle(item);
            children.push(clickable_info_row(
                &format!("files.item.{index}"),
                &item.name,
                &subtitle,
                None,
                if item.is_folder {
                    MaterialIcon::FolderRounded
                } else {
                    MaterialIcon::InsertDriveFileOutlined
                },
                self.selected_cloud == Some(index),
            ));
        }
        let mut actions = Vec::new();
        if self.cloud_page > 1 {
            actions.push(button("files.prev", "上一页", ButtonStyle::Outlined));
        }
        if self.cloud_has_more {
            actions.push(button(
                "files.next",
                "加载更多文件",
                ButtonStyle::Tonal,
            ));
        }
        if !actions.is_empty() {
            children.push(row("files.pages", 8.0, actions));
        }
        if let Some(index) = self.selected_cloud
            && let Some(item) = self.cloud_items.get(index)
            && !item.is_folder
        {
            children.push(material_card(
                "files.selected.card",
                [
                    heading("files.selected.title", item.name.clone(), 17.0),
                    body_text(
                        "files.selected.description",
                        if item.description.is_empty() {
                            "此文件没有附加简介。".into()
                        } else {
                            item.description.clone()
                        },
                    ),
                    small(
                        "files.selected.path",
                        format!("下载目录 · {}", download_root().display()),
                    ),
                    row(
                        "files.selected.actions",
                        8.0,
                        [
                            button("files.download", "下载", ButtonStyle::Filled),
                            button("files.clear_selection", "关闭", ButtonStyle::Text),
                        ],
                    ),
                ],
            ));
        }
        page_padding("files.cloud.body", children)
    }

    fn recycle_content(&self) -> View {
        let mut children = Vec::new();
        if let Some(error) = &self.recycle_error {
            children.push(
                AppErrorState::new("无法读取回收站", error.clone())
                    .retry("recycle.retry")
                    .view("files.recycle.error"),
            );
            return page_padding("files.recycle.body", children);
        }
        if self.recycle_loaded && self.recycle_items.is_empty() {
            children.push(
                AppEmptyState::new("回收站是空的", "删除的文件会出现在这里。")
                    .icon(MaterialIcon::DeleteSweepOutlined)
                    .view("files.recycle.empty"),
            );
            return page_padding("files.recycle.body", children);
        }
        if self.selected_recycle.is_some() {
            children.push(row(
                "files.recycle.actions",
                8.0,
                [button("recycle.restore", "恢复", ButtonStyle::Filled)],
            ));
        }
        for (index, item) in self.recycle_items.iter().enumerate() {
            let subtitle = if item.modified_at.is_empty() {
                String::new()
            } else {
                format!("删除时间 {}", item.modified_at)
            };
            children.push(clickable_info_row(
                &format!("recycle.item.{index}"),
                &item.name,
                &subtitle,
                None,
                if item.is_folder {
                    MaterialIcon::FolderOutlined
                } else {
                    MaterialIcon::InsertDriveFileOutlined
                },
                self.selected_recycle == Some(index),
            ));
        }
        page_padding("files.recycle.body", children)
    }

    fn library_page(&mut self) -> View {
        let leading = self
            .library_loaded
            .then(|| AppAutoPageBackButton.view("library.back", 32.0));
        let header = page_header(
            "library.header",
            "软件库",
            None,
            leading,
            vec![button("library.refresh", "刷新", ButtonStyle::Tonal)],
        );
        let widths = [26.0, 26.0, 26.0, 52.0];
        let bar = self.library_bar.view_scrolling(
            &AppCategoryBarViewOptions {
                width: PAGE_WIDTH - 40.0,
                label_widths: &widths,
                max_label_height: 18.0,
                desktop: true,
                rtl: false,
                actions_width: 0.0,
                transparent_window: false,
            },
            Vec::new(),
        );
        let body = match self.library_tab {
            0 => self.library_catalog_body(false),
            1 => self.library_catalog_body(true),
            2 => page_padding(
                "library.downloads.body",
                [AppEmptyState::new(
                    "下载服务不可用",
                    "当前构建未接入软件库下载协调器。",
                )
                .icon(MaterialIcon::DownloadRounded)
                .view("library.downloads.empty")],
            ),
            _ => page_padding(
                "library.projects.body",
                [AppEmptyState::new(
                    "还没有软件库工程",
                    "工程编辑器与打包流程尚未迁移。",
                )
                .icon(MaterialIcon::WorkspacesOutline)
                .view("library.projects.empty")],
            ),
        };
        fill_col(
            "page.library",
            0.0,
            [header, bar, scroll("library.scroll", body)],
        )
    }

    fn library_catalog_body(&self, list_mode: bool) -> View {
        if self.library_loaded {
            return self.library_folder_body();
        }
        let hint = if list_mode || self.library_search_mode == 1 {
            "筛选当前来源"
        } else {
            "搜索全部软件"
        };
        let submit_label = if list_mode || self.library_search_mode == 1 {
            "筛选来源"
        } else {
            "搜索软件"
        };
        let mut search_controls = Vec::new();
        let mut field = input("public-library-search-field", "", &self.library_query, hint);
        field.layout.grow = 1.0;
        search_controls.push(field);
        if !self.library_query.is_empty() {
            search_controls.push(button("library.clear", "清除搜索", ButtonStyle::Text));
        }
        search_controls.push(button("library.search", submit_label, ButtonStyle::Filled));
        let mut controls = vec![row(
            "public-library-search-row",
            8.0,
            search_controls,
        )];
        if !list_mode {
            controls.push(
                AppConnectedButtonGroup::new([
                    AppExpressiveButton::new("软件", ButtonStyle::Outlined)
                        .selected(self.library_search_mode == 0),
                    AppExpressiveButton::new("来源", ButtonStyle::Outlined)
                        .selected(self.library_search_mode == 1),
                ])
                .view("library.mode"),
            );
        }
        if let Some(summary) = &self.library_summary {
            controls.push(small(
                "library.summary",
                format!(
                    "{} 个官方来源 · {} 个合集 · {} 个节点",
                    summary.official, summary.composite, summary.nodes
                ),
            ));
            let _ = summary.searchable;
        } else if let Some(error) = &self.library_summary_error {
            controls.push(text(
                "library.summary.error",
                error.clone(),
                12.0,
                ColorRole::Error,
                false,
            ));
        }
        let mut children = vec![View::group("library.search.controls", controls).with_layout(
            Layout {
                direction: Direction::Column,
                gap: 8.0,
                padding: 16.0,
                stretch_children: true,
                ..Layout::default()
            },
        )];
        if let Some(error) = &self.catalog_error {
            children.push(
                AppErrorState::new("加载失败", error.clone())
                    .retry("library.retry")
                    .view("library.error"),
            );
            return page_padding("library.catalog.body", children);
        }
        if self.catalog_loaded && self.catalog_rows.is_empty() {
            let query_empty = self.library_query.trim().is_empty();
            let mut empty = AppEmptyState::new(
                "暂无内容",
                if query_empty {
                    "当前目录没有可显示的项目"
                } else {
                    "没有找到匹配项目"
                },
            )
            .icon(MaterialIcon::FolderOpenRounded);
            if !query_empty {
                empty = empty.action(button("library.clear", "清除搜索", ButtonStyle::Tonal));
            }
            children.push(empty.view("library.empty"));
            return page_padding("library.catalog.body", children);
        }
        for (index, node) in self.catalog_rows.iter().enumerate() {
            let subtitle = catalog_subtitle(node);
            let folder_like = matches!(
                node.kind.as_str(),
                "remoteSource" | "composite" | "folder" | "repository"
            ) || node.has_children;
            children.push(clickable_info_row(
                &format!("catalog.item.{index}"),
                &node.title,
                &subtitle,
                None,
                if folder_like {
                    MaterialIcon::FolderOutlined
                } else {
                    MaterialIcon::ArchiveOutlined
                },
                self.catalog_selected == Some(index),
            ));
        }
        if self.library_has_more {
            children.push(row(
                "library.pages",
                8.0,
                [button("catalog.next_page", "加载更多", ButtonStyle::Text)],
            ));
        }
        if let Some(index) = self.catalog_selected
            && let Some(node) = self.catalog_rows.get(index)
        {
            children.push(
                AppSettingsSection::new(
                    "所选项目",
                    [
                        settings_info_row(
                            Default::default(),
                            "library.selected.title.row",
                            &node.title,
                            (!node.description.is_empty()).then_some(node.description.as_str()),
                            (!node.publisher.is_empty()).then_some(node.publisher.as_str()),
                            Some(MaterialIcon::ArticleOutlined),
                        ),
                        settings_info_row(
                            Default::default(),
                            "library.selected.url.row",
                            "来源地址",
                            (!node.share_url.is_empty()).then_some(node.share_url.as_str()),
                            None,
                            Some(MaterialIcon::LanguageRounded),
                        ),
                    ],
                )
                .view("library.selected.section"),
            );
        }
        page_padding("library.catalog.body", children)
    }

    fn library_folder_body(&self) -> View {
        if let Some(error) = &self.catalog_error {
            return page_padding(
                "library.folder.body",
                [AppErrorState::new("加载失败", error.clone())
                    .retry("library.retry")
                    .view("library.folder.error")],
            );
        }
        let title = if !self.catalog_folder_title.is_empty() {
            self.catalog_folder_title.clone()
        } else {
            self.library_levels
                .last()
                .map(|level| level.title.clone())
                .unwrap_or_else(|| "软件库".into())
        };
        let mut children = vec![
            heading("library.folder.title", title, 18.0),
            small(
                "library.folder.count",
                format!("{} 项 · 第 {} 页", self.library_items.len(), self.library_page),
            ),
        ];
        if let Some(error) = self.library_status.strip_prefix("解析失败: ") {
            children.push(
                AppErrorState::new("加载失败", error)
                    .retry("library.retry")
                    .view("library.folder.parse_error"),
            );
            return page_padding("library.folder.body", children);
        }
        if self.library_items.is_empty() {
            children.push(
                AppEmptyState::new("暂无内容", "当前目录没有可显示的项目")
                    .icon(MaterialIcon::FolderOpenRounded)
                    .view("library.folder.empty"),
            );
        }
        for (index, item) in self.library_items.iter().enumerate() {
            children.push(clickable_info_row(
                &format!("library.item.{index}"),
                &item.title,
                &item.subtitle,
                None,
                if item.is_folder {
                    MaterialIcon::FolderOutlined
                } else {
                    MaterialIcon::InsertDriveFileOutlined
                },
                self.library_selected == Some(index),
            ));
        }
        let mut actions = Vec::new();
        if self.library_page > 1 {
            actions.push(button("library.prev", "上一页", ButtonStyle::Outlined));
        }
        if self.library_has_more {
            actions.push(button("library.next", "加载更多", ButtonStyle::Text));
        }
        if !actions.is_empty() {
            children.push(row("library.pages", 8.0, actions));
        }
        if let Some(index) = self.library_selected
            && let Some(item) = self.library_items.get(index)
        {
            children.push(
                AppSettingsSection::new(
                    "所选项目",
                    [
                        settings_info_row(
                            Default::default(),
                            "library.selected.title.row",
                            &item.title,
                            Some(if item.description.is_empty() {
                                "此项目没有附加简介。"
                            } else {
                                item.description.as_str()
                            }),
                            None,
                            Some(MaterialIcon::ArticleOutlined),
                        ),
                        settings_info_row(
                            Default::default(),
                            "library.selected.url.row",
                            "来源地址",
                            Some(item.url.as_str()),
                            None,
                            Some(MaterialIcon::LanguageRounded),
                        ),
                    ],
                )
                .view("library.selected.section"),
            );
        }
        page_padding("library.folder.body", children)
    }

    fn market_page(&self) -> View {
        let header = page_header(
            "market.header",
            "资源市场",
            Some("LanzouPlus 公共仓库目录"),
            None,
            vec![button("market.refresh", "刷新市场目录", ButtonStyle::Tonal)],
        );
        let mut field = input(
            "market.search",
            "",
            &self.market_query,
            "搜索仓库名称或 GitHub 地址",
        );
        field.layout.grow = 1.0;
        let mut search = vec![field];
        if !self.market_query.is_empty() {
            search.push(button("market.clear", "清空搜索", ButtonStyle::Text));
        }
        let search_row = row("market.search.row", 8.0, search).with_layout(Layout {
            direction: Direction::Row,
            gap: 8.0,
            padding: 16.0,
            ..Layout::default()
        });
        let mut children = vec![search_row];
        if !self.market_status.is_empty() {
            children.push(text(
                "market.status",
                self.market_status.clone(),
                13.0,
                ColorRole::Error,
                false,
            ));
        }
        if self.market_loaded {
            let mut summary = vec![format!("{} 个仓库", self.market_total)];
            if self.market_refresh_error.is_empty() && !self.market_version.is_empty() {
                summary.push("本地缓存".into());
                summary.push(format!("目录版本 {}", self.market_version));
            }
            children.push(small("market.summary", summary.join(" · ")));
        }
        let query = self.market_query.trim().to_lowercase();
        let visible = self
            .market_items
            .iter()
            .filter(|item| {
                query.is_empty()
                    || item.title.to_lowercase().contains(&query)
                    || item.publisher.to_lowercase().contains(&query)
                    || item.description.to_lowercase().contains(&query)
                    || item.url.to_lowercase().contains(&query)
            })
            .collect::<Vec<_>>();
        if self.market_loaded && self.market_items.is_empty() {
            if self.market_refresh_error.is_empty() {
                children.push(
                    AppEmptyState::new("没有符合条件的仓库", "目录暂无缓存项目，可刷新后重试。")
                        .icon(MaterialIcon::TravelExploreRounded)
                        .action(button("market.retry", "重新读取", ButtonStyle::Tonal))
                        .view("market.empty"),
                );
            } else {
                children.push(
                    AppErrorState::new("暂时无法读取市场目录", self.market_refresh_error.clone())
                        .retry("market.retry")
                        .view("market.error"),
                );
            }
        } else if self.market_loaded && visible.is_empty() {
            children.push(
                AppEmptyState::new("没有符合条件的仓库", "换个关键词，或清空搜索后重试。")
                    .icon(MaterialIcon::TravelExploreRounded)
                    .action(button("market.clear", "清空搜索", ButtonStyle::Tonal))
                    .view("market.no_results"),
            );
        } else {
            for item in visible {
                let mut subtitle = item.publisher.clone();
                if !item.version.is_empty() {
                    subtitle.push_str(" · 版本 ");
                    subtitle.push_str(&item.version);
                }
                if !item.description.is_empty() {
                    subtitle.push_str(" · ");
                    subtitle.push_str(&item.description);
                }
                children.push(plain_info_row(
                    &format!("market.item.{}.{}", item.title, item.version),
                    &item.title,
                    &subtitle,
                    MaterialIcon::ExtensionOutlined,
                ));
            }
        }
        let body = page_padding("market.body", children);
        fill_col(
            "page.market",
            0.0,
            [header, scroll("market.scroll", body)],
        )
    }

    fn settings_categories(&self) -> Vec<AppSettingsKeyedCategory> {
        vec![
            AppSettingsKeyedCategory::new(
                "lanzou",
                AppSettingsCategory {
                    label: "蓝奏".into(),
                    sections: vec![AppSettingsSection::new(
                        "来源与账号",
                        [
                            settings_info_row(
                                Default::default(),
                                "settings.lanzou.entry",
                                "蓝奏",
                                Some("来源概览、外观与账号会员"),
                                Some("Rust 核心"),
                                Some(MaterialIcon::FolderOutlined),
                            ),
                            settings_info_row(
                                Default::default(),
                                "settings.lanzou.session",
                                "当前账号",
                                Some(&self.session_label),
                                None,
                                Some(MaterialIcon::VerifiedOutlined),
                            ),
                            settings_info_row(
                                Default::default(),
                                "settings.lanzou.status",
                                "核心状态",
                                Some(&self.settings_status),
                                None,
                                Some(MaterialIcon::InfoOutlineRounded),
                            ),
                        ],
                    )],
                },
            ),
            AppSettingsKeyedCategory::new(
                "app",
                AppSettingsCategory {
                    label: "应用".into(),
                    sections: vec![AppSettingsSection::new(
                        "版本与更新",
                        [
                            settings_info_row(
                                Default::default(),
                                "settings.app.version",
                                "LanzouYOU Must You",
                                Some("首个 Must You 原生迁移版本"),
                                Some(APP_VERSION),
                                Some(MaterialIcon::InfoOutlineRounded),
                            ),
                            settings_info_row(
                                Default::default(),
                                "settings.app.plus",
                                "LanzouPlus 逻辑目标",
                                Some("当前最新正式版本"),
                                Some(TARGET_PLUS_VERSION),
                                Some(MaterialIcon::RefreshRounded),
                            ),
                            settings_info_row(
                                Default::default(),
                                "settings.app.core",
                                "Rust 核心",
                                Some(&format!("lanzouyou_core {}", lanzouyou_core::version())),
                                None,
                                Some(MaterialIcon::CodeRounded),
                            ),
                            settings_info_row(
                                Default::default(),
                                "settings.app.data",
                                "应用数据",
                                Some(&app_data_root().to_string_lossy()),
                                None,
                                Some(MaterialIcon::StorageRounded),
                            ),
                        ],
                    )],
                },
            ),
        ]
    }

    fn settings_page_view(&mut self) -> View {
        let categories = self.settings_categories();
        self.settings_page.set_categories(categories);
        let label_widths = [26.0, 26.0];
        let mut options =
            AppSettingsPageViewOptions::new(Size::new(PAGE_WIDTH as f32, 780.0), &label_widths);
        options.header = AppHeaderEnvironment {
            desktop: true,
            route_can_dismiss: false,
            ..AppHeaderEnvironment::default()
        };
        options.reduce_motion = true;
        let page = self.settings_page.view_measured(&options);
        let mut children = vec![page];
        if !self.status.is_empty() {
            children.push(
                small("settings.status", self.status.clone()).with_layout(Layout {
                    padding: 14.0,
                    ..Layout::default()
                }),
            );
        }
        View::group("page.settings", children).with_layout(Layout {
            direction: Direction::Column,
            grow: 1.0,
            stretch_children: true,
            ..Layout::default()
        })
    }
}

fn smoke_report() -> Result<Value, Box<dyn std::error::Error>> {
    let mut state = AppState::default();
    let _ = ViewApp::new(state.view(), |_| None)?;
    let login_open_routed = state.handle(Command::Click {
        key: "files.login.open".into(),
    }) && state.files_login_open;
    let login_validation_routed = state.handle(Command::Click {
        key: "files.login".into(),
    }) && state.login_error.as_deref() == Some("请输入账号");
    state.select_page(Page::Library);
    let _ = ViewApp::new(state.view(), |_| None)?;
    let catalog_count = state.catalog_rows.len();
    let catalog_titles_valid = state
        .catalog_rows
        .iter()
        .all(|row| !row.title.trim().is_empty() && row.title.trim() != "-");
    let library_mode_routed = state.handle(Command::Click {
        key: "library.mode.1".into(),
    }) && state.library_search_mode == 1;
    state.select_page(Page::Market);
    let _ = ViewApp::new(state.view(), |_| None)?;
    let market_search_routed = state.handle(Command::ChangeText {
        key: "market.search".into(),
        value: "工具".into(),
    }) && state.market_query == "工具"
        && state.handle(Command::Click {
            key: "market.clear".into(),
        })
        && state.market_query.is_empty();
    state.select_page(Page::Settings);
    let _ = ViewApp::new(state.view(), |_| None)?;
    let session = core_call(json!({"op": "session_info"}));
    Ok(json!({
        "schema": 1,
        "app": "LanzouYOU Must You",
        "version": APP_VERSION,
        "ui": "Must You AppAdaptiveNavigationView + AppPageHeader + AppCategoryBar + AppConnectedButtonGroup + AppEmptyState + AppErrorState + AppSettingsPage",
        "core_version": lanzouyou_core::version(),
        "target_lanzouplus_version": TARGET_PLUS_VERSION,
        "views_validated": ["files", "library", "market", "settings"],
        "command_routing": {
            "login_open": login_open_routed,
            "login_validation": login_validation_routed,
            "library_mode": library_mode_routed,
            "market_search_and_clear": market_search_routed
        },
        "catalog_summary": state.library_summary.as_ref().map(|summary| {
            json!({
                "official": summary.official,
                "composite": summary.composite,
                "nodes": summary.nodes,
                "searchable": summary.searchable
            })
        }),
        "catalog_loaded_nodes": catalog_count,
        "catalog_titles_valid": catalog_titles_valid,
        "session_info": session.map(|value| value.to_string()).unwrap_or_else(|error| format!("ERROR: {error}")),
        "data_root": app_data_root().to_string_lossy(),
        "download_root": download_root().to_string_lossy()
    }))
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    if std::env::args().any(|arg| arg == "--smoke") {
        println!("{}", serde_json::to_string_pretty(&smoke_report()?)?);
        return Ok(());
    }
    let mut state = AppState::default();
    if let Some(index) = std::env::args().position(|arg| arg == "--page")
        && let Some(name) = std::env::args().nth(index + 1)
    {
        state.select_page(match name.as_str() {
            "files" => Page::Files,
            "library" => Page::Library,
            "market" => Page::Market,
            "settings" => Page::Settings,
            other => return Err(format!("unknown --page value {other:?}").into()),
        });
    }
    let initial = state.view();
    let app = ViewApp::new(initial, move |command| {
        if state.handle(command) {
            Some(state.view())
        } else {
            None
        }
    })?
    .with_theme(ThemeConfig {
        dark: true,
        reduce_motion: true,
        ..ThemeConfig::default()
    });
    app.run(
        RunOptions::new("LanzouYOU · Must You", WINDOW_WIDTH, WINDOW_HEIGHT)
            .with_minimum_size(980.0, 620.0),
    )?;
    Ok(())
}
