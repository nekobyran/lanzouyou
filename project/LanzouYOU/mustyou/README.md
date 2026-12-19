# LanzouYOU · Must You 原生迁移版

本目录是 LanzouYOU 的 Must You / RustUI 原生 Rust 构建。界面不嵌入 Flutter、WebView 或浏览器控件，业务调用仓库内现有的 `lanzouyou_core`。

## 当前版本

- 版本：`1.0.3-mustyou.2`
- 界面运行时：Must You / RustUI 原生 `ViewApp`
- 逻辑核心：`project/LanzouYOU/native/lanzouyou_core`
- 目标 LanzouPlus 基线：`2.2.5`

## 界面组件

- `AppAdaptiveNavigationView` 与 `AppAdaptiveNavigationBar` 提供侧栏和四个主导航入口。
- `AppPageHeader`、`AppAutoPageBackButton`、`AppCategoryBar` 提供页头、返回和分类切换。
- `AppConnectedButtonGroup`、`AppExpressiveButton` 提供登录云盘选择和页面操作按钮。
- `AppEmptyState`、`AppErrorState` 提供空目录、无搜索结果、加载失败与重试状态。
- `AppSettingsPage`、`AppSettingsSection`、`AppSettingsTile`、`settings_info_row` 提供设置页、信息行和可点击列表行。
- `MaterialIcon`、语义颜色角色和 Material 3 主题由 Must You 共享组件提供。

## 已接入的核心能力

- 云盘账号登录、根目录与文件夹分页浏览、返回上级、退出登录。
- 当前目录搜索过滤、清除搜索和分页加载。
- 普通文件下载到 `下载/LanzouYOU`，显示核心返回的路径或错误。
- 回收站列表与单项恢复。
- 软件库目录统计、目录分页、来源节点读取和直接分享链接解析。
- LanzouPlus 公共 LZPMarket 目录读取、搜索过滤和缓存展示。
- Rust 核心版本与会话状态检查。
- LanzouPlus 2.2.1 的蓝奏网页链接 HTTP 升级 HTTPS。
- LanzouPlus 2.2.4 的空目录文案识别、无文本 `zt=1` 处理与密码错误保留。
- LanzouPlus 2.2.5 的搜索并发上限提升到 256，仍按可用内存和需求动态收缩。

## 验证

```powershell
lanzouyou-mustyou.exe --smoke
```

该命令验证四个页面视图能装入 RustUI 原生树，读取核心版本、会话、软件库真实目录统计，并检查登录校验、软件库模式切换和市场搜索命令路由。

## 迁移状态

当前构建仍是原生迁移的阶段性版本，没有达到字节级视觉一致。尚未迁入上传、收藏、资源市场详情与订阅、来源管理、工程编辑与打包、软件库下载协调器、优享版登录、安全会话存储、更新与反馈等页面和流程。LanzouPlus 2.2.x 的后台索引与递归子目录并发读取等差异也未全部移植。逐项证据和未完成清单位于工作区 `test/longterm/lanzouyou-mustyou-migration-20261219/`。
