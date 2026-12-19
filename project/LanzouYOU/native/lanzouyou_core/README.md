# LanzouYOU Rust Core

`lanzouyou_core` 是 LanzouYOU 的同步 Rust 网络与文件核心，产出 `cdylib` 和 `rlib`。Flutter 必须在 Dart isolate 中调用，避免同步上传、下载阻塞 UI isolate。

## C ABI

导出四个符号，解析与账号管理可以使用各自的独立入口：

```c
char *lanzouyou_dispatch(const char *request_json);
char *lanzouyou_parser_dispatch(const char *request_json);
char *lanzouyou_management_dispatch(const char *request_json);
void lanzouyou_free(char *response_json);
```

调用方必须用 `lanzouyou_free` 释放响应。所有响应固定为：

```json
{"ok":true,"data":{},"error":null}
```

或：

```json
{"ok":false,"data":null,"error":{"code":"...","message":"...","retriable":false}}
```

## Dispatch schema

### 账号管理（22 个）

- `login {account,password}`
- `restore_session {cookie}` / `logout {}` / `session_info {}`
- `list {folderId,page?,pageSize?}` / `move_targets {}`
- `mkdir {parentId,name,description}`
- `rename {id,isFolder,name}` / `move {id,isFolder,targetId}` / `delete {id,isFolder}`
- `share_info {id,isFolder}` / `set_password {id,isFolder,password}` / `set_description {id,isFolder,description}`
- `upload {folderId,path,compatWrap?,kind?,operationId?}`，`kind` 仅为 `auto|file`
- `prepare_icon {sourcePath,outputPath?}` / `set_icon {fileId,path}`
- `download {id,name?,destination,operationId?}`
- `copy {id,isFolder,name,targetId,tempDir}`
- `recycle_list {}` / `recycle_restore {id,isFolder}` / `recycle_purge {id,isFolder}` / `recycle_empty {}`

以上为 22 个账号管理 `op`，与 Dart `RustCloudService` 和 `docs/lanzouyou-api.md` 的契约表一一对应。

### 公开软件库（8 个）

- `library_probe {source}` / `library_browse {sourceId,shareUrl,password,page?,refresh?}`
- `library_search {query,sources,options?,operationId?}` / `library_collect {items,sources}`
- `library_resolve {sourceId,shareUrl,password}` / `library_download {sourceId,shareUrl,password?,destinationDirectory,operationId?}`
- `library_describe {sourceId,shareUrl,password}`
- `library_fetch_asset {url, purpose}`：`purpose` 必须为 `image`（保留原图字节、格式与尺寸，最多 16 MiB）或 `icon`（PNG 缩略图，不超过 256×256，输入最多 1 MiB）。

目录与索引另有 `catalog_collect {storageRoot,targets,recursive?,operationId?}`，每个 target 必须且只能包含 `nodeId` 或 `itemRef`；它按目录节点收集文件并保留类型化目标。`index_configure {storageRoot,enabled,paths?,categories?,recursive?}`、`index_start {storageRoot,operationId,force?,userRequested?}` 和 `index_status {storageRoot}` 管理后台索引，运行操作使用通用控制接口。`library_browse` 可接收核心返回的 `scopeRef`；搜索 `options.sourceKind` 取 `all`、`lanzou` 或 `website`。这些实现见 [`src/model.rs`](src/model.rs)、[`src/library/catalog_collect.rs`](src/library/catalog_collect.rs) 和 [`src/library/background_index.rs`](src/library/background_index.rs)，本轮集成门禁仍待完成。

### 离线重打包（2 个）

- `library_repackage_android {templatePath,outputPath,runtimeConfig,iconPath?,signingIdentityPath}`
- `library_repackage_windows {templatePath,outputPath,runtimeConfig,iconPath?}`

### 操作控制

- `operation_status {operationId}`
- `operation_pause {operationId}` / `operation_resume {operationId}`
- `operation_cancel {operationId}`
- `operation_forget {operationId}`

以上为常用接口摘要；完整操作和 JSON 样例以 `src/model.rs` 为准。LZPMarket、工程、分类与索引接口见下方共享协议文档。

`upload`、`download`、`library_download` 与 `library_search` 只有在调用方传入 `operationId` 时才注册为可控操作。标识必须是 1–64 位 ASCII 字母、数字、点、下划线或连字符；注册表最多保留 128 项，满额时只淘汰最早的终态项。`operation_status/cancel/forget` 绕过账号会话与公开软件库长锁，因此运行中的上传、下载和搜索可以被轮询或请求取消；`operation_forget` 只清理已经 `succeeded/cancelled/failed` 的终态项。固定状态字段为 `operationId`、`kind`、`state`、`completedUnits`、`totalUnits`、`bytesTransferred`、`totalBytes`、`itemsFound`：上传/下载报告字节进度，跨源搜索按源/页协作检查取消并报告已完成源数与结果数。

生产管理与上传端点固定为 `https://pc.woozooo.com` 和 `https://up.woozooo.com`。实现包含 gzip 响应自动解压、请求超时、幂等 GET 的有限重试、非幂等结果不明确保护、`acw_sc__v2`、cookie 过期映射、列表分页、递归目录移动/复制、回收站操作，以及任意扩展名的兼容包尾上传/下载还原。

Woozooo 的文件改名 `task=46` 会保留原扩展名；`rename` 的文件分支会从调用方给出的完整目标名中取 stem 再发送，目录分支仍发送完整名称。回收站文件恢复后位于账号根目录，不保证回到删除前目录；上层需要恢复到指定目录时必须再调用 `move` 并回读确认。

`prepare_icon` 支持直接图片、APK launcher，以及 Windows 上的 Win32 EXE 图标提取，输出最大 144×144、严格小于 100,000 字节的 PNG；Android 不提取 EXE。`set_icon` 在同一串行会话中执行 `task 41 → 短期 OSS → task 38(type=2) → task 41`，响应只返回 `fileId`。OSS 只允许 HTTPS `imgup.woozooo.com`，回读只允许 HTTPS `image.dmpdmp.com`；不接受 host 通配、URL 凭据、非标准端口或跨 host 重定向。短期表单与对象键不写入响应、日志或磁盘。

公开软件库使用与管理端 Cookie 隔离的会话。production 输入会先把 LanzouMax 兼容的旧域名写法的分享路径规范到 `https://www.lanzouw.com`，但实际普通分享页网络请求仍只允许 `lanzouw.com`、`lanzoui.com` 及其普通 ASCII 子域，并拒绝 URL 凭据、尾点、IDN 与任何显式端口；二次验证仅能进入同一受信 `*.dmpdmp.com` origin 的 HTTPS `/file` 范围，重定向和 Ajax 路径逐跳复核。目录探测始终比较 Android/Desktop UA 并记忆优选，按当前 HTML 模板分离首页/后续页节流，`zt=4` 退避上限 8400 ms；直链兑换首次等待 1900 ms，只有远端明确仍为 pending 时才在同一 endpoint/form/referer/Cookie 会话中等待 250 ms 后再交换一次。默认关闭 API 搜索并保留目录解析；显式开启 API 搜索时，将同一源的 API 快路与 BFS 目录补全并行调度，以活跃源而不是阶段数计算逻辑并发；进程级网络 worker 按设备可用并行度自适应，慢源到达 `sourceSwitchDelayMs` 后轮转到队尾并立即补位，结果不会丢弃。每个网络步骤有 12 秒硬上限，解析、搜索、退避和下载都协作响应操作取消。请求和源偏好缓存均以 512 源为上限。公开网络请求共享进程级长寿命 Tokio runtime，其中异步 worker 与包括 DNS 在内的 blocking worker 均按设备可用并行度自适应；已由操作取消而分离的 OS 阻塞工作不会在 `LibraryTransport` 析构时反向卡住调用线程，释放后仍可安全复用运行时。非受信直链只解析一次 DNS，要求所有地址均为公网，并把已验证地址直接绑定到实际请求，避免校验后再次解析；IPv4、IPv6、映射/兼容地址与 NAT64 内嵌私网均会阻断。`library_fetch_asset` 支持受信官方图标、GitHub 原始资源和发布者头像，以及经过公网地址校验的 HTTPS 图片。普通重定向保持同源；GitHub 头像入口可以转交给 `avatars.githubusercontent.com`，并重新校验和绑定该主机。图片模式保留原图，图标模式返回不超过 256×256 的 PNG。

`library_download` 复用同一真实解析会话，并逐跳验证直链后把响应流写入 `destinationDirectory` 内的唯一隐藏 `.part`。下载不设全局总时长上限，持续分段传输的大文件不会因总耗时被中断；单次网络读取的空闲上限为 15 秒，停滞后会有界返回，并在该边界检查取消请求。文件名由远端标题净化并拦截路径穿越、控制字符及 Windows 设备名；成功以平台 no-clobber 原子发布，已有同名文件固定返回 `already_exists`，取消或失败会清理临时文件。若底层文件系统不支持任何安全原子发布方式，则返回 `atomic_publish_unsupported`，不会退回可覆盖目标的普通重命名。成功数据只包含 `path`、`fileName`、`bytesWritten`，不会返回直链或访问码。

两个重打包 `op` 只修改单份预构建模板，不调用 Flutter、Gradle 或 Cargo。模板和应用生成由对应模板任务维护；五架构包须在本轮构建和验收完成后生成。

公开优享分享解析实现在 [`src/library/premium_share.rs`](src/library/premium_share.rs)：显式密码优先，否则读取分享 URL 的 `code`，并按分享中的目录、文件选择定位内容。相关本地夹具及本轮完整门禁待验证，不代表真实账号或端到端下载已验收。

同仓库私有 Java 的 [`PremiumPublicShare`](../../../lanzou-native-java/app/src/main/java/cc/nkbr/lanzouplus/PremiumPublicShare.java) 以该 Rust 实现为协议移植依据；对应本地 HTTP 测试为 [`CloudPremiumPublicShareProtocolTest`](../../../lanzou-native-java/app/src/test/java/cc/nkbr/lanzouplus/CloudPremiumPublicShareProtocolTest.java)。

核心不记录账号、密码、cookie 或响应正文。`login` / `restore_session` 的 `data.cookie` 仅用于交给 Flutter 安全存储；`session_info` 不返回 cookie。

## 实现依据

LanzouYOU 复用 LanzouPlus 的统一资源市场 [lanzoumarket.nkbr.cc](https://lanzoumarket.nkbr.cc)
及其现有 LZPMarket 协议，不维护独立 YOU 市场、独立市场账号、点赞或市场级收藏。
v2 分类、GitHub 仓库、LZP1 编解码、目录索引和更新通道同步见
[`docs/lanzouyou-lzpmarket.md`](../../../../docs/lanzouyou-lzpmarket.md)。
AES CTR 128 位大端计数器参考 [RustCrypto block modes](https://github.com/RustCrypto/block-modes)，
复用本项目已有的 `aes` 0.9；zlib 发布流复用 [flate2-rs](https://github.com/rust-lang/flate2-rs)，
语义版本比较复用 [semver](https://github.com/dtolnay/semver)。

- OpenList `drivers/lanzou` 固定版本 `eb48671202247406a451187a8c62fae943acfc3b`：登录、`doupload.php` 任务、分页、上传和分享直链流程。
- OpenList `drivers/lanzou` 当前版本（`main` `3b28270a4066ea52943a69ecddd850d83f7e8bdc`，协议变更 [`e1d88b0`](https://github.com/OpenListTeam/OpenList/commit/e1d88b071fbd70770f34c38f5df54359e7525d72)）：`findJSVarFunc` 取最后非空赋值、`ajaxfile.php`/`ajaxm.php` 接口族、`/fn?` 内页 `domain1/domain2` 绝对 apifile 地址与 `wp_sign`/`ajaxdata` 下载表单。差异明细见仓库 `verification/full-parity-20261013/openlist-driver-current-diff.json`。
- LanZouCloud-API 固定版本 `3bb917f6baf873d83b1e8e6fb2df74c60c4d8cb3`：目录递归移动、回收站表单、格式限制和兼容上传行为。

OpenList 使用 AGPL-3.0；本 crate 只把固定 commit 作为可追溯的协议行为参考，是独立 Rust 实现且不包含上述项目源码。若未来复制、修改、链接或分发 OpenList 派生代码，必须先评估并履行适用的 AGPL 义务。自动化测试只连接进程内本地 HTTP mock。

## 验证

```powershell
cargo fmt --all --check
cargo check --all-targets
cargo clippy --all-targets -- -D warnings
cargo test --all-targets
```

截至 2026-10-17 的 1.8.8alpha 独立核心交付记录记载 600 项测试、严格 Clippy 和 Windows DLL 的 27 项联网及持久化验收；详见[历史交付记录](../../../../docs/benchmarks/v1.8.8alpha/DELIVERY.md)。记录引用的 `verification/v188/you-core/` 在当前工作区缺失，不能作为本轮可重查的原始日志。本轮 2026-11-04 的核心全量回归退出码为 1，见 [`core-full-regression-20261104.log`](../../../../verification/plus-ui-parity-20261101/core-full-regression-20261104.log)；后续修复及门禁结果待完成。

2026-07-14 的独立授权生产冒烟使用当时的 Rust FFI 完成了登录、会话读取、根目录列表和退出；管理冒烟使用当时创建的临时对象完成了文件与目录操作。测试没有调用全局清空回收站，不能替代本轮验证。

上述历史冒烟中提取码管理和无提取码公开下载分别验证过；当时带提取码分享页的边缘下载 POST 返回 HTTP 405，带提取码下载未完成端到端验证。更多证据边界见 [`docs/lanzouyou-api.md`](../../../../docs/lanzouyou-api.md)。

## 独立核心发布

工作区 `command/longterm/Invoke-FlutterClient.ps1` 的 `RustCoreCheck`、`RustCoreTest` 和 `BuildRustCoreRelease` 分别执行严格检查、测试和五架构库构建。发布库使用单任务、体积优化和 thin LTO；Windows x64、Windows ARM64、Android ARMv7、Android ARM64、Android x64 按顺序构建。

`command/longterm/Package-LanzouYOURustCore.ps1` 将五个对应库、Rust 源码、资源、测试与协议文档压缩为独立 ZIP，并逐字节回读原生库与内置资源。`command/longterm/Sync-LanzouPrivateSource.ps1 -CoreOnly` 只同步该核心范围；用 `-CorePackage` 指定已经验收的核心 ZIP。
