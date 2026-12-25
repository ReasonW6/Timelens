# CLAUDE.md

This file provides guidance to Claude Code (claude.ai/code) when working with code in this repository.

Timelens 是仅面向 Windows 11 的本地优先活动观察应用（Rust 2024 + windows-rs + Slint + SQLCipher）。产品术语以 [CONTEXT.md](CONTEXT.md) 为准（如 Application identity、Focus interval、Monitoring gap、Snapshot omission 等），写代码、注释和文案时沿用这些词，不要混用 "_Avoid_" 中列出的说法。

## 构建与验证

Rust 版本由 `rust-toolchain.toml` 固定（1.94.1）。SQLCipher 的 vendored OpenSSL 需要原生 Perl（Git for Windows 自带的 Perl 不行），本机已放在 `.tools/` 下：

```powershell
$env:OPENSSL_SRC_PERL = "$PWD\.tools\strawberry-perl-5.34.3.1\perl\bin\perl.exe"
```

与 CI（`.github/workflows/ci.yml`）一致的检查：

```powershell
cargo fmt --all -- --check
cargo clippy --locked --workspace --all-targets --all-features -- -D warnings
cargo test --locked --workspace --release -- --test-threads=2
```

- 单个 crate / 单个测试：`cargo test --release -p timelens-storage <测试名>`。
- 测试大多是各源文件内的 `#[cfg(test)]` 模块。DPAPI 相关测试需要当前 Windows 用户的凭据上下文。
- 要用到单实例锁的测试先调 `timelens_ipc::use_instance_scope`，换成本进程自己的锁名，不和已安装的 Timelens 抢。
- 观察层的 `a_new_hook_tells_whether_the_one_in_use_still_works` 要装真的钩子、发模拟输入；桌面不接受模拟输入时（CI 就是）会跳过，日志里有一行 `SKIPPED`。改了钩子的代码，以及发版前，在真机上跑一次：`cargo test -p timelens-observer a_new_hook`。
- 安装器回归：`Invoke-Pester -Script .\installer\tests\startup.Tests.ps1`（Pester 3.4.0）。改权限和找数据目录的用例要在管理员终端里跑，否则会跳过。
- 安装包：先 `cargo build --release -p timelens-app -p timelens-collector`，再 `& '.\.tools\innosetup-7.0.2-x64\ISCC.exe' 'installer\Timelens.iss'`，产物在 `dist/`（安装器版本取自 release 构建，即 `Cargo.toml`）。
- `ui-capture.yml`（改到代码的 PR 和手动触发；推到 main 时只构建，给 PR 留缓存）在 Windows 上用 `design_fixture` 生成合成数据，再以 `TIMELENS_QA_CAPTURE` + `TIMELENS_QA_HEADLESS=1` 跑调试构建（runner 是关了 UAC 的管理员，而 Timelens 拒绝提权运行，所以这两步在 runner 上临时建一个普通用户来跑），把各页面截图转成 PNG 作为 artifact 上传（保留 3 天；手动触发时勾选 `screenshots_in_log` 会同时以 base64 写进作业日志，给拿不到 artifact 存储的地方用）。任何一帧没截到或没写出，QA 运行以 1 退出，这一步失败；新增页面时把它加进 `qa.rs` 的 `STEPS`，就会出现在截图里。
- `windows` 和 `windows-sys` 的 features 写在各 crate 自己的 `Cargo.toml` 里，workspace 只定版本：用到新的 Win32 模块就在用它的那个 crate 里加，不要加回 workspace（那样只有界面才用的 API 也会声明给提权采集器）。整个 workspace 一起编译时 features 会合并，少写了也能过，所以 CI 另外逐个 `cargo check -p <crate>`；依赖已经开了的 features 这一步也查不出来，仍要自己写全。
- 其他工作流：
  - `audit.yml` 在 `Cargo.lock` 变动时和每周跑 `cargo audit`。
  - `installer.yml` 用只读 token 构建并用 ISCC 编译安装包：改到 `installer/**`、应用图标、版本资源或根 `Cargo.toml` 的 PR 会跑，发版时由 `release.yml` 调用，也可以手动触发（产物保留 1 天）。
  - `release.yml` 由 `v<版本>` 标签触发：先核对标签和 `Cargo.toml` 的 `version` 一致（改版本号时 `Cargo.lock` 要一起提交，CI 都带 `--locked`）、标签指的提交已合进 main，再调 `installer.yml` 出安装包，最后由唯一有写权限、不跑仓库代码的 `publish` 作业创建草稿 Release，需人工试装后发布。标签检查写在被标记的提交自己的工作流里，只防手误；谁能创建 `v*` 标签要靠仓库设置里的标签规则集。
  - 第三方 action 钉到提交 SHA，后面注释写版本，由 Dependabot 更新；GitHub 自己的 `actions/*` 用大版本标签。

本地运行与调试：

- 核心是单实例的，运行前先关闭已安装的 Timelens；用 `--data-dir <目录>`（或 `TIMELENS_DATA_DIR`）指向隔离数据。
- 管理员账户下，采集器以普通权限、又不带 `--data-dir` / `--pipe-name`（或 `TIMELENS_DATA_DIR`）启动会直接退出：正式数据只收经登录任务提权的采集器。
- 采集器自检：`cargo run -p timelens-collector -- --observe-windows-once`、`-- --observe-window-events-seconds 10`。
- 调试构建可设 `TIMELENS_QA_CAPTURE=<目录>` 依次截取主要页面后自动退出；`TIMELENS_QA_VIEWPORT=WxH` 固定窗口尺寸（无头模式默认 1440×900，缩放 1.0）。
- 再加 `TIMELENS_QA_HEADLESS=1` 则在内存中用软件渲染器出图：不弹窗口、不建托盘、使用独立管道，也不占用单实例锁，所以已安装的 Timelens 可以照常运行和采集。此模式必须配合独立的 `--data-dir`（拒绝已安装实例的数据集），可先用 `design_fixture` 示例生成合成数据：

  ```powershell
  cargo run -p timelens-storage --example design_fixture -- <空目录的绝对路径>
  $env:TIMELENS_QA_CAPTURE = "<截图目录>"; $env:TIMELENS_QA_HEADLESS = "1"
  cargo run -p timelens-app -- --data-dir <同一数据目录>
  ```
- 合成数据：`crates/timelens-storage/examples/`（如 `cargo run --release -p timelens-storage --example milestone2_capacity -- --data-dir <空目录>`，`inspect_dataset` 用于查看数据集）。

## 架构总览

进程模型（见 `docs/adr/0001`、`0002`、`0004`）：

- **`timelens-app`（`Timelens.exe`，普通权限）**：托盘 + Slint UI + 唯一的 SQLite 写入者。`main.rs` 中 `Storage` 被包在 `Arc<Mutex<_>>` 里，由 UI 线程、命名管道服务线程（`collector_link.rs`，接收采集器批次并 `ingest().event_batch`）、快照调度线程和启动几分钟后开始、每小时一次的维护线程（完整性检查 + 保留期清理）共享。耗时查询放到后台线程，经 `mpsc` 回到 UI 线程；窗口隐藏时通过 `ui_refresh.rs` 推迟刷新。
- **`timelens-collector`（`Timelens.Collector.exe`，提权登录任务）**：窄职责，**不得链接数据库、UI 或网络**。通过 `timelens-observer` 观察窗口与输入，把未确认的数据存在 32 MiB 带校验的环形 spool（`spool.rs`），溢出时从最旧的 run 开始整段淘汰、保留最新数据，并在原处留下显式 Monitoring gap；核心只收从头开始且连续的 run，不能只丢一个 run 的开头，所以积压到容量的八分之一时采集循环会无缝换一个 run（等手上没有还在计的分钟时才换）。`delivery.rs` 是投递线程：失败就退避，同一个原因只记一次日志。`live.rs` 发送统计页的实时输入预览（票据 20），直接发给核心、不进 spool。
- **控制目录 `%LOCALAPPDATA%\Timelens`**（`local_config.rs`）：放在加密数据集之外，存数据位置指针 `data-location.txt`，以及界面语言、界面缩放、暂停截止时间、主题等需要在恢复窗口或数据集不可用时也能读到的设置；诊断日志 `timelens.log`、`collector.log`（各 ≤1 MiB，只记错误信息）也在这里。新增此类设置时沿用这个模式，不要写进数据库，并把文件名加进 `local_config.rs` 的 `CONTROL_FILES`，卸载删数据时才会一起删掉（只有记暂存目录位置的 `WORK_DIRECTORIES_FILE` 例外：都清干净了它自己会删，磁盘没接上、或者里面有疑似副本又认不准的目录就留着）。卸载删数据成功、但还可能有副本留在这些地方，或者数据已经不在记录的位置（可能是上次删掉的，也可能被移走了）时，核心把位置写进 `timelens.log` 并以 20 退出；`maintenance.ps1` 和 `Timelens.iss` 认这个数，照常卸载并提示一句，其他非零退出码才算失败，三处要一起改。

共享库：

- `timelens-ipc`：版本化、限长的 Protobuf 协议（`prost` 手写 `#[derive(Message)]`，无 .proto/build 脚本）和命名管道互认证。握手校验同用户、同会话、真实 PID、固定可执行文件名和对端目录，采集器任务要求提权时还校验对端已提权（`peer.rs`，边界见 `docs/adr/0005`）；读写都有截止时间（`pipe.rs`），核心一直用同一个管道实例。采集和核心都要遵守的规则也放这里：采集策略 `privacy.rs`、在用户能改的目录里安全写文件 `plain_file.rs`（提权采集器新建或覆盖文件一律用它，不会顺着别人放的链接写到别处）、哪些是 Windows 自己的界面 `system_component.rs`；调用 DPAPI 也只走这里的 `dpapi.rs`（解密结果用完清零）。协议版本 `PROTOCOL_VERSION` 在 `lib.rs`，改线格式时需同步升级（两份 README 末尾也写着当前协议版本和 schema 版本，一并更新）。管道名带协议版本，两端版本不同就互相连不上，采集器把数据留在 spool；升级后 spool 里还可能有旧版本写的批次，所以旧字段要么继续接受、要么转换，不能直接删掉。
- `timelens-observer`：不读取窗口标题的窗口分类、应用身份解析、虚拟桌面查询和输入计数。低级钩子可能被 Windows 悄悄移除，而且键盘和鼠标的各算各的：`input.rs` 的 `HookWatch` 用系统最后一次输入的时间来核对，疑似漏了就在旧钩子旁边试装一个新的，两个都收到说明旧的没坏（触摸之类本来就不经过钩子），只有新的收到才换掉旧的，并记一段输入缺口。
- `timelens-storage`：DPAPI 封装数据密钥 + SQLCipher + WAL。迁移是 `migrations.rs` 中按版本递增的 `MIGRATIONS` 数组（部分 SQL 通过 `include_str!` 引入 `*-schema.sql`），`LATEST_SCHEMA_VERSION` 就是最后一项的版本，版本号必须从 1 起连续（编译时检查）；迁移失败会从加密备份恢复。连接只有 `Storage` 持有，按领域取视图：`ingest()`（`ingest.rs`，采集批次入库）、`timeline()`（`timeline.rs`，时间线、系统区间与覆盖）、`input()`（输入计数与键频）、`applications()`（已知应用、合并与删除历史）、`categories()`（应用分类）、`collection()`（采集策略）、`snapshots()`（快照策略与图片）、`backup()`（导出与恢复）、`maintenance()`（`maintenance.rs`，保留期、完整性检查、清除全部、释放内存），视图类型由 `views.rs` 生成。`Storage` 自己只留数据集整体的事：打开、所在位置与迁移、版本、健康与隔离状态，以及还没打开数据集时用的关联函数（恢复前准备、损坏恢复、迁移位置检查、清理中断后留下的暂存目录、只读打开）；新的领域操作放进对应视图，不要再往 `Storage` 上堆方法。面向用户的拒绝原因是 `refusal.rs` 的 `Refusal` 枚举（`StorageError::Refused`），文案由 app 的 `storage_errors.rs` 走 i18n 翻译，storage 里不写中文提示；其中既有改一改就能重试的，也有数据损坏、完整性检查失败这类重试没用的，不要把 `Refused` 一律当成可重试。`StorageError::Integrity` 只用于存下来的数据真的损坏或自相矛盾；调用方传错参数用 `InvalidRequest`，此刻用不了、稍后可以再来的用 `Unavailable`。`timeline_cache.rs` 是纯内存的视图缓存（Projection，可丢弃重建）。按时间范围读区间的查询一律从结束时间那一侧进索引（`ended > 起点`，另取 `ended IS NULL` 的开着的行，另一侧写成 `+started < 终点` 不让它挑索引），新查询补一条 `fixtures::assert_reads_through` 的测试；开着的行只算到 `observed_until()`（采集器最后一次上报再加 90 秒），不要直接延到现在。统计页「全部记录」用 `timeline_totals.rs` 的 `all_until`，逐行累加、不留明细。自动清理用哪个时间由 `retention_clock.rs` 判断（系统时间可能是错的，各种走法见文件开头的表）：和上次信得过的时间对得上就按系统时间；超前时一次最多多清一天、每小时一次，照着走满一天才信它、一次补齐；落后时不记，走满一天才改记录。含睡眠的开机时长（`GetTickCount64`；QPC 和 `Instant` 也可能）醒来时会跟着系统时间一起被改，证明不了睡着那段，所以两次读数隔了一天以上就当应用重启过。改这里先改表和对应的测试。空间上限和当天的快照只看真实时间。用户点的清理用 `apply_retention_and_compact`；改策略用 `apply_changed_retention`，只有真的缩短的那一种马上按当前时间清，其余照自动清理走。其余：`keys.rs` 数据密钥文件与换密钥（新密钥先存成 `data-key.dpapi.next`，数据库换过去以后才顶替旧文件，打开时按数据库认哪一把来收尾；收尾没成也照样打开，所以取密钥文件一律用 `Storage::key_path()`，不要自己拼文件名）、`database.rs` 加密连接的打开、检查、隔离标记（`Quarantine` 分「数据损坏」和「密钥没确认、重启就好」，界面提示不同）和 `checkpoint()`（要靠日志已经全部并回数据库时一律用它，直接执行 PRAGMA 会漏掉被读者挡住的情况）、`staging.rs` 文件替换与暂存目录、`collection.rs` 采集策略、应用合并与删除历史、输入统计和系统区间、`categories.rs` 应用分类与趋势用的聚焦区间、`snapshots.rs` 快照、`coverage.rs` 数据覆盖、`crypto.rs` 快照加密与哈希、`snapshot_container.rs` 加密快照容器、`portable.rs` 便携备份、`recovery.rs` 损坏恢复、`relocation.rs` 数据迁移位置。要整体生效的文件或目录一律经 `staging.rs` 的 `SideFile`（写在旁边、落盘后替换）或 `StageDir`（暂存目录），不要各自写临时文件再改名；暂存目录里有一个一直独占打开的标记文件，启动时只清理带标记、又没人占着的，别按名字删目录；中断后的样子用 `faults.rs` 在测试里注入故障来核对。`lib.rs` 只放错误类型、`Storage` 和打开流程，各模块自己写明 `use`，不靠 `use super::*` 从它取东西。

UI：`build.rs` 用 `slint-build` 编译入口 `ui/app.slint`（导出 `AppWindow`、恢复窗口 `RecoveryWindow` 和 Rust 要用的类型与状态），`main.rs` 通过 `slint::include_modules!()` 引入生成代码。`run_window` 只负责组装：各页面的 Rust 绑定分散在 `*_ui.rs`（`timeline_ui`、`collection_ui`、`data_ui`、`general_ui`，统计页应用列表 `apps_ui`、趋势 `trend_ui`、分类设置 `categories_ui`，快照 `snapshot_ui`，保留期与清理 `maintenance_ui`，状态栏 `status_ui`），共享的界面状态在 `state.rs`，文案格式化在 `labels.rs`，定时刷新在 `ui_tick.rs`；首页连续时间线在 `history.rs`/`history_cache.rs`，统计页实时输入在 `live_input.rs`。需要真窗口的测试放在 `window_tests.rs`（或用它的 `Drawn`）：在内存里搭一个主窗口，不碰桌面。

`ui/` 下一页一个文件，`main-window.slint` 只剩外壳：侧栏（`sidebar.slint`）、内容页（`timeline-page.slint`、`snapshot-page.slint`、`stats-page.slint`）、详情栏的停靠，以及浮在上面的设置（`settings-sheet.slint`，各分页在 `settings-*.slint`）、右键菜单 `item-menu.slint`、确认框 `dialogs.slint`、看图窗 `photo-viewer.slint` 和提示条 `toast.slint`；多处共用的小组件在 `parts.slint` 和 `theme.slint`。界面与 Rust 之间的属性和回调不放在 `AppWindow` 上，而是放进各页自己的 global：`state.slint` 里的 `ShellState`、`RangeState`、`TimelineState`、`StatsState`、`SnapshotState`、`SettingsState`、`ModalState`，加上各面板文件里的 `CollectionState`、`DataState`、`TrendState`、`CategoryState`。页面、分页、动作和阶段用 `actions.slint` 里的枚举表示，不传数字代号。提示条一律经 `status_ui` 的 `show_result`（做完了）、`show_progress`（正在做）、`show_failure`（出错）写：种类由写的一方说明，不从文字里猜。`.slint` 文件都平放在 `ui/`，不建子目录：文案测试只读这一层。

国际化（`i18n.rs`）：源文本是简体中文，另有 zh-TW、en、ja、ko 四种翻译，放在 `crates/timelens-app/lang/<语言>/LC_MESSAGES/`。`.slint` 中的 `@tr(...)` 对应 `timelens-app.po`（由 `slint-build` 打包），Rust 中的 `tr!`/`trn!` 对应 `messages.po`（由 `build.rs` 生成查找表）。新增或改动任何界面文案都要在四种语言的对应 `.po` 中补齐，占位符保持一致，否则测试 `every_shown_text_is_translated_with_the_same_arguments` 会失败。安装器文案在 `installer/Timelens.iss` 的 `[CustomMessages]` 中，同样覆盖五种语言。

安装器（`installer/`）：Inno Setup 7 脚本 + 注册 Limited/Highest 两个登录任务的 PowerShell 脚本。提权组件安装在 `C:\Program Files\Timelens` 并收紧 ACL；因为没有代码签名，这个目录权限与握手中的对端路径校验是防止提权替换的安全边界，修改安装路径或握手逻辑时要一并考虑。提权脚本在 `param` 之后第一句就把 `PSModulePath` 收到系统自带的模块，之前（含参数默认值）不许调用任何 cmdlet；改 ACL 一律走 `path-safety.ps1` 的 `Open-InstallPath` / `Set-HandleSecurity`，不按路径改；安装目录以外的数据目录由核心以用户身份创建。

## 界面线程与后台任务

- **界面线程不阻塞。** 回调和定时刷新里只做内存里的事；读写数据库、解码图片、扫目录、等文件对话框或别的进程，都放到后台线程，结果经 `mpsc` 或 `upgrade_in_event_loop` 送回来。现有代码还有没做到的（例如 `ui_tick.rs` 每 2 秒的刷新仍在界面线程上查询），是已知遗留，新代码不要照着写。global 的句柄不能带进别的线程，在闭包里用 `window.global::<…>()` 重新取。
- **点一下就开始的长任务用 `background.rs`。** `Actions::begin()`（或会提示「正在处理数据」的 `begin_or_report()`）占住唯一的名额，`Action::run` 在后台排队拿锁、做完放开名额再报结果，要回到界面线程收尾的用 `run_then`。没有名额之分的后台工作直接用 `with_storage`。不要再手写「占用标志 + 开线程 + 取锁 + 发状态」。文件和文件夹对话框只走 `file_dialog.rs`：在界面线程用 `Owner::of` 取所属窗口，在后台线程里打开。
- **吃内存或磁盘的重活排队。** 备份、恢复、清理、拍快照这类用 `heavy_task.rs` 的 `run` 一次只做一件。快照调度只等 5 秒，还没轮到就把这一次记成 Snapshot omission，不补拍；缩略图不参加排队。
- **读应用图标和名字在 `app_icon.rs` 自己的线程上。** 界面先画占位，`UiTick` 收到读好的再补上；`icon_cache.rs` 装满时先降清晰度，不丢应用。
- **界面线程上取存储锁只用 `storage_lock.rs` 里不会久等的两种：** 定时刷新用 `try_lock_storage`，拿不到就跳过这一轮；一次点击里很快的读写可以用 `lock_storage_now`，最多等 300 毫秒，拿不到就说正在处理数据。`lock_storage` 会一直等，给后台线程用；例外是启动时搭建主窗口（`run_window`、`data_ui::install`、`collection_ui::install`），那时窗口还没显示。新代码优先把查询挪到后台，而不是用 `lock_storage_now`。
- **后台失败要退避。** 会自己重来的循环、定时刷新和重连，连续失败时间隔要逐次拉长并有上限，成功一次就复位，做法参照 `snapshot.rs` 的 `failure_backoff`（1 秒起，翻倍到 5 分钟）。同一个原因只提示或记录一次，不要每轮弹一次。用户亲手点的动作失败了只报告，不自动重试。

## 必须遵守的产品约束

- 只记录用户可切换的顶层窗口；同一应用的多个窗口重叠时间不重复累计。
- 不采集窗口标题、网址、文档内容、剪贴板或原始按键序列；输入只保留聚合计数（Minute input bucket、Daily key frequency）。统计页的实时输入预览（含逐键闪烁和键位数字实时增加）是允许的例外，边界见票据 20、21：只在对应页面显示时发送，不落盘、不进日志；界面只为尚未入库的分钟保留逐键累计数，该分钟出现在下一次读取的已入库计数中即丢弃（最迟随预览 10 分钟过期），离开逐键页时一并丢弃，不攒按键序列。
- UI 保持普通权限；不要给采集器增加新的能力面。AI 总结已移除（票据 18），应用不发起网络请求。
- 未知/缺失数据要显式记录（Monitoring gap、Snapshot omission、Data availability record），不要推测或补齐。
- 低 CPU、低内存、小安装体积是硬性约束（常驻进程组 100 MiB 门槛）。

## 文档入口

- 规划与决策：`docs/wayfinder/README.md` → `docs/wayfinder/timelens-v1/map.md`（已解决票据、数据/隐私合同；AI 任务合同已由票据 18 取代）。新的阻塞性决策应新建 Wayfinder 票据并从地图链接，不要改写已解决票据的结论；不要依赖 `.scratch/`。
- 架构决策：`docs/adr/`（0003 已被 0004 取代）。
- 界面验收与设计：`design-qa.md`、`docs/design/`。
- 文档以简体中文书写。README 有两份：默认的英文 `README.md` 和中文 `README.zh-CN.md`，修改时两份同步更新。
