# LanzouYOU · Must You 原生迁移版

本目录是 LanzouYOU 的首个 Must You / RustUI 原生 Rust 构建。界面不嵌入 Flutter、WebView 或浏览器控件，业务调用仓库内现有的 `lanzouyou_core`。

## 当前版本

- 版本：`1.0.3-mustyou.1`
- 界面运行时：Must You / RustUI 原生 `ViewApp`
- 逻辑核心：`project/LanzouYOU/native/lanzouyou_core`
- 目标 LanzouPlus 基线：`2.2.5`

## 已迁入的功能

- 自适应桌面壳与文件、软件库、资源市场、设置四个主导航入口。
- 云盘账号登录、根目录与文件夹分页浏览、退出登录。
- 普通文件下载到 `下载/LanzouYOU`，并显示核心返回结果或错误。
- 回收站列表与单项恢复。
- 蓝奏公开分享链接目录解析、访问密码、分页与子目录浏览。
- LanzouPlus 公共 LZPMarket 目录读取与缓存展示。
- Rust 核心版本与会话状态检查。

## 验证

```powershell
lanzouyou-mustyou.exe --smoke
```

该命令验证四个页面视图能装入 RustUI 原生树，并读取核心版本和会话状态。正式发布前还应执行 Windows Release 构建和实际窗口渲染检查。

## 迁移状态

Flutter 工程继续保留为参考实现。当前构建是首个可运行的原生迁移版本，已具备主要入口和真实的云盘、公开目录、市场核心调用，但尚未达到 Flutter 全量页面的逐字节视觉对照。逐文件阻断清单和证据位于工作区 `test/longterm/lanzouyou-mustyou-migration-20261219/`。
