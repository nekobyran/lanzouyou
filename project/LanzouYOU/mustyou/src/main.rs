use std::{fs, path::PathBuf};

use rustui::{
    core::{ButtonStyle, ColorRole, Command, Direction, Layout, MaterialIcon, Size, View, Widget},
    flutterdesign::{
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
    },
    material::ThemeConfig,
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
    subtitle: String,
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

struct AppState {
    page: Page,
    navigation: AppAdaptiveNavigationView,
    files_bar: AppCategoryBar,
    library_bar: AppCategoryBar,
    settings_page: AppSettingsPage,
    files_pane: FilesPane,
    files_login_open: bool,
    account: String,
    password: String,
    logged_in: bool,
    session_label: String,
    folder_stack: Vec<(String, String)>,
    cloud_items: Vec<CloudRow>,
    cloud_loaded: bool,
    cloud_page: u32,
    cloud_has_more: bool,
    selected_cloud: Option<usize>,
    recycle_items: Vec<CloudRow>,
    recycle_loaded: bool,
    selected_recycle: Option<usize>,
    library_url: String,
    library_password: String,
    library_tab: usize,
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
            account: String::new(),
            password: String::new(),
            logged_in: false,
            session_label: "未登录".into(),
            folder_stack: vec![("-1".into(), "全部文件".into())],
            cloud_items: Vec::new(),
            cloud_loaded: false,
            cloud_page: 1,
            cloud_has_more: false,
            selected_cloud: None,
            recycle_items: Vec::new(),
            recycle_loaded: false,
            selected_recycle: None,
            library_url: String::new(),
            library_password: String::new(),
            library_tab: 0,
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
    View::button(key, label, style)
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

fn section_empty(key: &str, title: &str, subtitle: &str, icon: MaterialIcon) -> View {
    AppSettingsSection::new(
        "",
        [settings_info_row(
            Default::default(),
            &format!("{key}.row"),
            title,
            Some(subtitle),
            None,
            Some(icon),
        )],
    )
    .view(key)
}

fn clickable_info_row(
    key: &str,
    title: &str,
    subtitle: &str,
    trailing: Option<&str>,
    icon: MaterialIcon,
    selected: bool,
) -> View {
    let row = settings_info_row(
        Default::default(),
        &format!("{key}.row"),
        title,
        Some(subtitle),
        trailing,
        Some(icon),
    );
    let target = View::new(key, Widget::HitTarget { label: title.into() }).with_children([row]);
    if selected {
        View::new(
            &format!("{key}.selected"),
            Widget::Surface {
                color: ColorRole::SecondaryContainer,
                radius: 10.0,
            },
        )
        .with_children([target])
    } else {
        target
    }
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
                    let size = item["size"].as_str().unwrap_or("");
                    let description = item["description"].as_str().unwrap_or("");
                    let password = item["hasPassword"].as_bool().unwrap_or(false);
                    let mut subtitle = if is_folder {
                        "文件夹".to_owned()
                    } else if size.is_empty() {
                        "文件".to_owned()
                    } else {
                        format!("文件 · {size}")
                    };
                    if password {
                        subtitle.push_str(" · 有访问密码");
                    }
                    if !description.is_empty() {
                        subtitle.push_str(" · ");
                        subtitle.push_str(description);
                    }
                    CloudRow {
                        id: item["id"].as_str().unwrap_or("").to_owned(),
                        name: item["name"].as_str().unwrap_or("未命名").to_owned(),
                        is_folder,
                        subtitle,
                        description: description.to_owned(),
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
                    let mut subtitle = if is_folder {
                        "目录".to_owned()
                    } else if size.is_empty() {
                        "文件".to_owned()
                    } else {
                        format!("文件 · {size}")
                    };
                    if !source.is_empty() {
                        subtitle.push_str(" · ");
                        subtitle.push_str(source);
                    }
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
            icon: icon("nav.files.icon", MaterialIcon::FolderOutlined, ColorRole::OnSurfaceVariant),
            selected_icon: icon("nav.files.selected", MaterialIcon::FolderRounded, ColorRole::Primary),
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
            selected_icon: icon("nav.settings.selected", MaterialIcon::SettingsOutlined, ColorRole::Primary),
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
                self.selected_cloud = None;
                self.status = format!("已读取 {} 项", self.cloud_items.len());
            }
            Err(error) => {
                self.cloud_loaded = true;
                self.cloud_items.clear();
                self.status = format!("读取云盘失败: {error}");
            }
        }
        true
    }

    fn load_recycle(&mut self) -> bool {
        match core_call(json!({"op": "recycle_list"})) {
            Ok(data) => {
                self.recycle_items = parse_cloud_items(&data);
                self.recycle_loaded = true;
                self.selected_recycle = None;
                self.status = format!("回收站共 {} 项", self.recycle_items.len());
            }
            Err(error) => {
                self.recycle_loaded = true;
                self.recycle_items.clear();
                self.status = format!("读取回收站失败: {error}");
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
                let refresh_error = data["refreshError"].as_str().unwrap_or("");
                if refresh_error.is_empty() {
                    self.market_status = format!(
                        "已显示 {} / {} 个仓库，目录版本 {}",
                        self.market_items.len(),
                        self.market_total,
                        data["version"].as_str().unwrap_or("未知")
                    );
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
                self.market_status = format!("读取市场失败: {error}");
            }
        }
        true
    }

    fn select_page(&mut self, page: Page) {
        self.page = page;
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
                true
            }
            Command::Click { key } if key == "files.login.back" => {
                self.files_login_open = false;
                true
            }
            Command::Click { key } if key == "files.login" => {
                if self.account.trim().is_empty() || self.password.is_empty() {
                    self.status = "请输入账号和密码".into();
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
                        self.password.clear();
                        self.session_label = self.account.trim().to_owned();
                        self.folder_stack = vec![("-1".into(), "全部文件".into())];
                        self.files_pane = FilesPane::Cloud;
                        self.files_bar.set_selected(0, true);
                        self.recycle_loaded = false;
                        self.status = "登录成功，正在读取根目录".into();
                        self.open_cloud(1)
                    }
                    Err(error) => {
                        self.status = format!("登录失败: {error}");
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
                self.session_label = "未登录".into();
                self.folder_stack = vec![("-1".into(), "全部文件".into())];
                self.cloud_items.clear();
                self.cloud_loaded = false;
                self.cloud_has_more = false;
                self.recycle_items.clear();
                self.recycle_loaded = false;
                self.selected_cloud = None;
                self.selected_recycle = None;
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
            Command::Click { key } if key == "files.next" => self.open_cloud(self.cloud_page + 1),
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
            Command::Click { key } if key == "library.open" => {
                let url = self.library_url.trim().to_owned();
                if url.is_empty() {
                    self.library_status = "请先粘贴蓝奏分享链接".into();
                    return true;
                }
                self.library_levels.clear();
                self.library_levels.push(LibraryLevel {
                    title: "解析结果".into(),
                    url,
                    password: self.library_password.clone(),
                });
                let level = self.library_levels[0].clone();
                self.browse_library(level, 1)
            }
            Command::Click { key } if key == "library.back" => {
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
                if let Some(mut level) = self.library_levels.last().cloned() {
                    if level.password.is_empty() {
                        level.password = self.library_password.clone();
                    }
                    self.browse_library(level, self.library_page)
                } else {
                    false
                }
            }
            Command::Click { key } if key == "library.prev" => {
                if let Some(level) = self.library_levels.last().cloned() {
                    self.browse_library(level, self.library_page.saturating_sub(1).max(1))
                } else {
                    false
                }
            }
            Command::Click { key } if key == "library.next" => {
                if let Some(level) = self.library_levels.last().cloned() {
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
                    "library.url" if self.library_url != value => self.library_url = value,
                    "library.password" if self.library_password != value => {
                        self.library_password = value;
                    }
                    _ => return false,
                }
                true
            }
            Command::Click { key } if key.starts_with("files.item.") => {
                let index = key["files.item.".len()..].parse::<usize>().ok();
                let Some(index) = index else { return false };
                let Some(item) = self.cloud_items.get(index).cloned() else {
                    return false;
                };
                if item.is_folder {
                    self.folder_stack.push((item.id, item.name));
                    self.open_cloud(1)
                } else {
                    self.selected_cloud = Some(index);
                    self.status = format!("已选择 {}", item.name);
                    true
                }
            }
            Command::Click { key } if key.starts_with("recycle.item.") => {
                let index = key["recycle.item.".len()..].parse::<usize>().ok();
                let Some(index) = index else { return false };
                if index >= self.recycle_items.len() {
                    return false;
                }
                self.selected_recycle = Some(index);
                self.status = format!("已选择回收站项目 {}", self.recycle_items[index].name);
                true
            }
            Command::Click { key } if key.starts_with("library.item.") => {
                let index = key["library.item.".len()..].parse::<usize>().ok();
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
        let body = match self.files_pane {
            FilesPane::Cloud => self.cloud_content(),
            FilesPane::Transfers => page_padding(
                "files.transfers.body",
                [
                    section_empty(
                        "files.transfers.empty",
                        "当前没有传输任务",
                        "下载会同步执行并立即在底部报告结果，实时任务列表仍待后续迁移。",
                        MaterialIcon::DownloadRounded,
                    ),
                ],
            ),
            FilesPane::Recycle => self.recycle_content(),
        };
        let mut children = vec![header, bar, scroll("files.scroll", body)];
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

    fn files_logged_out_page(&self) -> View {
        if self.files_login_open {
            let leading = Some(AppAutoPageBackButton.view("files.login.back", 32.0));
            let header = page_header("files.login.header", "登录 LanzouYOU", None, leading, vec![]);
            let card = material_card(
                "files.login.card",
                [
                    heading("files.login.title", "登录蓝奏云", 18.0),
                    small(
                        "files.login.note",
                        "凭据只交给本地 Rust 核心，不写入本应用的配置文件。",
                    ),
                    input("login.account", "账号", &self.account, "手机号或邮箱"),
                    input("login.password", "密码", &self.password, "账号密码"),
                    button("files.login", "登录并读取根目录", ButtonStyle::Filled),
                ],
            );
            let body = View::group("files.login.body", [card]).with_layout(Layout {
                direction: Direction::Column,
                padding: 24.0,
                grow: 1.0,
                ..Layout::default()
            });
            return fill_col(
                "page.files",
                0.0,
                [header, scroll("files.login.scroll", body)],
            );
        }
        let header = page_header("files.header", "文件", None, None, vec![]);
        let body = page_padding(
            "files.login.required.body",
            [
                heading("files.login.required.title", "登录后查看私人文件", 18.0),
                small(
                    "files.login.required.note",
                    "搜索、公共列表、下载记录和软件库浏览仍可免登录使用。",
                ),
                row(
                    "files.login.required.actions",
                    0.0,
                    [button("files.login.open", "登录账号", ButtonStyle::Filled)],
                ),
            ],
        );
        fill_col(
            "page.files",
            0.0,
            [header, scroll("files.login.required.scroll", body)],
        )
    }

    fn cloud_content(&self) -> View {
        let current = self
            .folder_stack
            .last()
            .map(|(_, title)| title.clone())
            .unwrap_or_else(|| "全部文件".into());
        let mut children = vec![small(
            "files.cloud.location",
            format!(
                "全部文件 / {} · 第 {} 页 · 账号 {}",
                current, self.cloud_page, self.session_label
            ),
        )];
        let mut actions = Vec::new();
        if self.cloud_page > 1 {
            actions.push(button("files.prev", "上一页", ButtonStyle::Outlined));
        }
        if self.cloud_has_more {
            actions.push(button("files.next", "下一页", ButtonStyle::Tonal));
        }
        if !actions.is_empty() {
            children.push(row("files.pages", 8.0, actions));
        }
        if self.cloud_loaded && self.cloud_items.is_empty() {
            children.push(section_empty(
                "files.cloud.empty",
                "当前目录为空",
                "可刷新后重试，或返回上级目录。",
                MaterialIcon::FolderOutlined,
            ));
        } else {
            for (index, item) in self.cloud_items.iter().enumerate() {
                children.push(clickable_info_row(
                    &format!("files.item.{index}"),
                    &item.name,
                    &item.subtitle,
                    if item.is_folder { Some("打开目录") } else { None },
                    if item.is_folder {
                        MaterialIcon::FolderOutlined
                    } else {
                        MaterialIcon::InsertDriveFileOutlined
                    },
                    self.selected_cloud == Some(index),
                ));
            }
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
                            button("files.download", "下载文件", ButtonStyle::Filled),
                            button("files.clear_selection", "取消选择", ButtonStyle::Text),
                        ],
                    ),
                ],
            ));
        }
        page_padding("files.cloud.body", children)
    }

    fn recycle_content(&self) -> View {
        let mut children = Vec::new();
        let mut actions = Vec::new();
        if self.selected_recycle.is_some() {
            actions.push(button("recycle.restore", "恢复所选", ButtonStyle::Filled));
        }
        if !actions.is_empty() {
            children.push(row("files.recycle.actions", 8.0, actions));
        }
        if self.recycle_loaded && self.recycle_items.is_empty() {
            children.push(section_empty(
                "files.recycle.empty",
                "回收站为空",
                "删除的文件会出现在这里。",
                MaterialIcon::DeleteSweepOutlined,
            ));
        } else {
            for (index, item) in self.recycle_items.iter().enumerate() {
                children.push(clickable_info_row(
                    &format!("recycle.item.{index}"),
                    &item.name,
                    &item.subtitle,
                    Some("选择"),
                    if item.is_folder {
                        MaterialIcon::FolderOutlined
                    } else {
                        MaterialIcon::InsertDriveFileOutlined
                    },
                    self.selected_recycle == Some(index),
                ));
            }
        }
        page_padding("files.recycle.body", children)
    }

    fn library_page(&mut self) -> View {
        let leading = (self.library_loaded && !self.library_levels.is_empty())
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
            0 => self.library_search_body(),
            1 => page_padding(
                "library.list.body",
                [section_empty(
                    "library.list.empty",
                    "来源列表尚未载入",
                    "当前版本已接入分享链接解析，注册表来源列表仍需继续迁移。",
                    MaterialIcon::AppsRounded,
                )],
            ),
            2 => page_padding(
                "library.downloads.body",
                [section_empty(
                    "library.downloads.empty",
                    "没有软件库下载任务",
                    "从目录文件发起下载后，任务记录会显示在这里。",
                    MaterialIcon::DownloadRounded,
                )],
            ),
            _ => page_padding(
                "library.projects.body",
                [section_empty(
                    "library.projects.empty",
                    "没有本地工程",
                    "工程编辑器与打包流程仍待迁移。",
                    MaterialIcon::RuleFolderOutlined,
                )],
            ),
        };
        fill_col(
            "page.library",
            0.0,
            [header, bar, scroll("library.scroll", body)],
        )
    }

    fn library_search_body(&self) -> View {
        let mut url_input = input(
            "library.url",
            "输入公开分享链接",
            &self.library_url,
            "https://www.lanzouw.com/...",
        );
        url_input.layout.grow = 1.0;
        let mut source_children = vec![row(
            "library.source.row",
            12.0,
            [
                url_input,
                button("library.open", "解析来源", ButtonStyle::Filled),
            ],
        )];
        if self.library_loaded {
            source_children.push(input(
                "library.password",
                "访问密码（可选）",
                &self.library_password,
                "没有密码可留空",
            ));
        }
        let form = View::group("library.source.form", source_children).with_layout(Layout {
            direction: Direction::Column,
            gap: 12.0,
            max_width: Some(760.0),
            stretch_children: true,
            ..Layout::default()
        });
        let mut children = vec![form, small("library.status", self.library_status.clone())];
        if self.library_loaded {
            if self.library_items.is_empty() {
                children.push(section_empty(
                    "library.empty",
                    "此来源没有可显示项目",
                    "请确认分享链接与访问密码。",
                    MaterialIcon::FolderOutlined,
                ));
            } else {
                let current = self
                    .library_levels
                    .last()
                    .map(|level| level.title.clone())
                    .unwrap_or_default();
                children.push(small(
                    "library.location",
                    format!("{} · 第 {} 页", current, self.library_page),
                ));
                let mut actions = Vec::new();
                if self.library_page > 1 {
                    actions.push(button("library.prev", "上一页", ButtonStyle::Outlined));
                }
                if self.library_has_more {
                    actions.push(button("library.next", "下一页", ButtonStyle::Tonal));
                }
                if !actions.is_empty() {
                    children.push(row("library.pages", 8.0, actions));
                }
                for (index, item) in self.library_items.iter().enumerate() {
                    children.push(clickable_info_row(
                        &format!("library.item.{index}"),
                        &item.title,
                        &item.subtitle,
                        if item.is_folder { Some("打开目录") } else { None },
                        if item.is_folder {
                            MaterialIcon::FolderOutlined
                        } else {
                            MaterialIcon::ArchiveOutlined
                        },
                        self.library_selected == Some(index),
                    ));
                }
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
        }
        page_padding("library.body", children)
    }

    fn market_page(&self) -> View {
        let header = page_header(
            "market.header",
            "资源市场",
            Some("LanzouPlus 公共仓库目录"),
            None,
            vec![button("market.refresh", "刷新市场目录", ButtonStyle::Tonal)],
        );
        let mut children = vec![small("market.status", self.market_status.clone())];
        if self.market_loaded && self.market_items.is_empty() {
            children.push(section_empty(
                "market.empty",
                "市场暂无缓存项目",
                "联网刷新后显示 LanzouPlus 公共市场目录。",
                MaterialIcon::TravelExploreRounded,
            ));
        } else {
            for (index, item) in self.market_items.iter().enumerate() {
                let mut subtitle = item.publisher.clone();
                if !item.version.is_empty() {
                    subtitle.push_str(" · 版本 ");
                    subtitle.push_str(&item.version);
                }
                if !item.description.is_empty() {
                    subtitle.push_str(" · ");
                    subtitle.push_str(&item.description);
                }
                children.push(clickable_info_row(
                    &format!("market.item.{index}"),
                    &item.title,
                    &subtitle,
                    Some(item.url.as_str()),
                    MaterialIcon::WidgetsOutlined,
                    false,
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
    state.select_page(Page::Library);
    let _ = ViewApp::new(state.view(), |_| None)?;
    state.select_page(Page::Market);
    let _ = ViewApp::new(state.view(), |_| None)?;
    state.select_page(Page::Settings);
    let _ = ViewApp::new(state.view(), |_| None)?;
    let session = core_call(json!({"op": "session_info"}));
    Ok(json!({
        "schema": 1,
        "app": "LanzouYOU Must You",
        "version": APP_VERSION,
        "ui": "Must You AppAdaptiveNavigationView + AppPageHeader + AppCategoryBar + AppSettingsPage",
        "core_version": lanzouyou_core::version(),
        "target_lanzouplus_version": TARGET_PLUS_VERSION,
        "views_validated": ["files", "library", "market", "settings"],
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
