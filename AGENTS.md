# AGENTS.md

本文件记录 dvm 的工程约束和验证方法。用户安装、命令教程、故障处理和手动还原步骤见 [README.md](README.md)。**改变行为、命令、路径或限制时，同时更新两份文档和相关 CLI 帮助。**

## 1. 工作边界

- dvm 提供独立的 Rust CLI（`dvm.exe`）和 GPUI 图形界面（`dvmUI.exe`），通过 NTFS junction 管理官方 DeepSeek Harness Desktop 固定读取的 `profiles/desktop`。不修改 DSH 本体或安装目录，不管理 `dsh --profile web` 等其他独立实例。用户界面和文档以中文为主，错误应给出可操作的提示。
- **不提供 API 凭据隔离。** dvm 切换 profile 内的插件和模型偏好，沿用 DSH 的全局凭据和环境变量，不为各版本保存、替换或回滚全局密钥。这样不会因切换 Desktop 而改写其他实例使用的凭据。`new` 只保证创建时目录为空，`create` 按文件复制，包含写在源目录文件里的密钥和凭据引用。第三方工具后续写入的配置不受 dvm 控制。
- 发布目标仅限 Windows 10/11 x64 + MSVC。项目采用 MIT 许可证，修改、分发时保留 `LICENSE` 中的版权与许可声明。
- **测试禁止操作真实的 `%USERPROFILE%\.dsh` 或结束真实 Desktop。** 代理本身可能就在 Desktop 进程树中。文件测试用 `tempfile`，CLI 测试显式设置临时 `DSH_HOME`、清除继承的 `DVM_HOME` 和 `DVM_DSH_EXE`，用唯一的 `DVM_DSH_CMDLINE_MARKER` 识别假 Desktop。对真实安装最多手动运行只读的 `dvm status`。
- 状态不明时优先等待或报错。不得为缩短测试时间放宽 `safe` / `wait`。磁盘日志不能提供事务性 checkpoint，终止 Desktop、切换链接和重新启动也不构成原子操作。

### 分支

- `main` 只保留 Windows 发布实现，不引入 Unix 代码路径。
- `dev` 保留 Windows / Unix 混合开发实现。Windows 通用修复应同步到 `dev`，保留已有平台分支。Unix 专用改动仅提交到 `dev`，不要合入 `main`。
- 跨平台说明只写在本文件。其他文档不要提及 Unix 分支。开发分支上的本机测试不能替代 Windows 验证。
- `dev` 的 Linux CLI 和 GPUI 支持官方 x64 AppImage。Linux 用目录符号链接、日志等待和 GIO 回收站。协作插件和命名管道在 Windows 启用。其他 Unix 开发路径沿用原有行为。

## 2. 数据和命令约定

```text
$DSH_HOME/                         默认 %USERPROFILE%\.dsh
  profiles/desktop                 Desktop 固定入口，接管后为 junction
  dvm/                             默认 $DVM_HOME，可独立覆盖
    versions/<name>/               版本的真实目录
    lock                           同一版本库的 fs2 跨进程锁
  sessions/**/session.v4.jsonl     明文日志，只读
  sessions/**/session.v4.jsonl.zstd  多帧压缩日志，只读
```

版本由文件系统和入口链接推导，无版本元数据库。用 `Paths::discover` 解析路径，显示时去掉 Windows `\\?\` 前缀。版本名必须经过 `util::validate_name`，长度 1–80，以 ASCII 字母或数字开头，仅允许 ASCII 字母、数字、`-`、`_`、`.`，禁止末尾点、路径分隔符和 Windows 保留设备名。判断活动版本统一用 `CurrentProfile::is_active`，忽略 ASCII 大小写，包括 CLI 预检、列表和持锁后的底层操作。

| 命令 | 必须保持的语义 |
| --- | --- |
| `init [NAME]` / `adopt NAME` | `init` 默认名为 `default`。只接管真实存在、尚未受管的目录。缺失、链接、未知类型或目标被占用均拒绝。 |
| `use NAME` / `switch NAME` | 先检查目标和当前状态，持锁后复查。已激活则无操作，目标不存在等错误必须在停止 Desktop 前报出。协作等待和重启见第 7 节。仅此命令支持 `--no-restart`。 |
| `new NAME` | 持锁独占创建真实空目录，不读取来源文件，不复制插件、设置或 API 凭据，不安装 `dvm-bridge`。不激活，不停止或重启 Desktop，不接受来源或停止选项。保留共享的 `DSH_HOME` 和环境变量配置。 |
| `create NAME [--from NAME_OR_PATH]` / `clone` | 复制当前 profile、指定版本或路径，不激活。仅当来源位于活动 profile 内才走停止流程，复制非活动版本不能结束 Desktop。 |
| `list` / `ls`、`current` / `cur`、`status` / `st` | 只读。`list` 标出活动版本并显示未接管、悬空或未知链接。`status` 显示路径、插件安装情况、识别方式和进程状态，仅检测到单棵 Desktop 进程树时判定工作状态。版本库读取错误须明确报告。`list --json` 提供入口描述、接管状态及版本的活动标记。 |
| `plugin install NAME` / `plugin remove NAME` | 完全退出 Desktop 后对指定受管版本安装或移除协作插件。 |
| `rename OLD NEW` | 只重命名已存在的非活动版本。即使新旧名字相同，也要先验证源版本和活动状态。 |
| `remove NAME` / `rm` | 只把非活动版本移入 Windows 回收站。需要交互确认或 `--yes` / `-y`，非交互无确认必须拒绝。回收失败禁止回退到永久删除。 |

`init`、`adopt`、`use`、`create` 共享 `--on-busy <kill|safe|wait>`、`--timeout <秒>`（正整数）和 `--poll-ms <毫秒>`（默认 50，范围 20–5000）。入口在 `src/main.rs`，停止策略在 `src/busy.rs`。修改选项时同步 `StopArgs`、`StopOptions`、帮助、文档和回归测试。

### GPUI 界面

- Windows 上用 `--features gui` 构建两个可执行文件；`dvm.exe` 可以独立构建和运行。图形界面只调用同目录的 `dvm.exe`，在后台执行命令、读取结果和状态，继承同一组路径及识别环境变量。
- 界面可用「创建空白版本」调用 `new`。界面默认显式选择 `wait` 和 600 秒等待期限，允许选择其他策略。写操作须由表单确认；回收确认后才传 `--yes`。每次执行后重新读取版本和诊断。
- 通过关闭子进程的标准输入请求取消 `init`、`use`、`create` 和 `remove`，CLI 将请求传递到现有取消守卫。界面须等待已经开始的终止和回收返回；关闭界面不会强杀 CLI。界面的切换遵循第 7 节的插件握手和重启规则。

## 3. 文件操作与回滚

1. 修改版本库时持有 `$DVM_HOME/lock`。该锁只串行化同库 dvm 操作。版本必须是 `versions` 的真实直接子目录，目标名称被文件、目录或悬空链接占用时不可覆盖。临时路径检查遇到权限或 I/O 错误要直接报错。
2. 入口检查、创建、移动和移除使用 `src/link.rs`。区分 `Missing`、`RealDir`、`DirLink`、`OtherLink`、`Other`。用 `symlink_metadata`、`FileTypeExt::is_symlink_dir` 和 `read_link` 区分链接，不能靠目标存在性猜测悬空链接类型。
3. 创建目录链接使用 `junction::create`，无需管理员权限或开发者模式。不要使用 `junction::exists` / `get_target`，junction 2.1.0 内部以 share mode 0 打开重解析点，Desktop 持有目录时可触发共享违规（os error 32）。保留独占句柄回归测试。
4. Windows 上用 `fs::remove_dir` 删除目录链接本身。`junction::delete` 会留下空目录，禁止使用。不得对可能是链接的路径调用 `remove_dir_all`。递归清理限于确认归属、类型为真实目录的目标，不能清除未成功创建的目录或回滚需要的备份。
5. `use` 在 `profiles` 同目录准备新 junction，复查取消和 Desktop 状态，将原链接移至临时名，再安装并验证新链接。失败时尝试把原链接移回，成功后才清理旧链接。失败信息需说明恢复结果及遗留备份位置。
6. `init` 同卷先在入口旁准备临时 junction，复查后移动真实目录、安装并验证入口。跨卷先复制、准备入口并复查，再备份原目录、安装并验证链接，最后删除备份。`create` 先独占创建暂存根目录，空来源也能复制。发布前再次检查取消和必要的 Desktop 状态。
7. 复制时不递归进入目录链接。内部链接按最终版本路径重定向，兼顾入口别名、真实路径和大小写差异。外部链接保持原目标。创建文件符号链接权限不足时可回退到复制文件内容。同卷接管和重命名还需修正内部绝对链接，保留相对链接。替换期间保留原链接，失败时逆序恢复并尝试恢复原目录名。
8. `new` 无需已有 profile。检查目标占用及入口悬空链接，拒绝因补齐目标而隐式激活。复查取消后用单次 `fs::create_dir` 发布空目录，失败时不得清理抢先出现的目标。由 Desktop 首次启动时初始化，之后可按第 7 节手动安装插件。
9. 创建目录前拒绝位于 profile 内的版本库。入口指向版本子目录时也要保护该版本，拒绝重命名或移入回收站。禁止 `new`、`create` 和 `rename` 补齐悬空入口所指的版本路径。
10. `remove` 持锁复核后，用 `InterruptGuard` 保护 Windows Shell 的 `ITransferSource::RecycleItem`。调用前检查取消，开始后等待系统返回。不得清空回收站或覆盖同名版本。用户从回收站还原到原位后，版本由文件系统重新识别。

## 4. 结束 Desktop 的顺序

1. **识别进程。** 使用 `DVM_DSH_EXE` 或默认安装路径，并用独立的 `dsh-desktop-host` 脚本参数辅助识别。安装路径未知可能漏检，应提示配置，禁止宽泛匹配。`DVM_DSH_CMDLINE_MARKER` 仅供测试和开发，完全替代正常识别。
2. **确认身份。** 进程身份由 PID 和 Windows 创建时间共同确定。核对父进程不能晚于子进程，折叠同树内的重复根。身份无法核实、dvm 在目标树中、存在多个独立根或等待期间主进程更换时拒绝停止，显式 `kill` 也不豁免。不要用单份日志推断多个实例的工作状态。
3. **选择策略。** 未检测到 Desktop 可继续操作。只有日志明确空闲才允许自动停止。有活动或不确定时，交互终端接受 `1/2/3` 或 `kill/safe/wait`。无效输入、EOF 或非交互且未指定策略均取消。初判空闲后出现活动或不确定状态，无显式策略时必须恢复已挂起的进程并报错。
4. **等待和取消。** `--timeout` 只适用于 `safe` / `wait`，限制轮询休眠不超过剩余时间。在等待循环、冻结前和最终终止前复查期限及 Ctrl+C。超时或取消时不开始终止，不改 profile。用 `InterruptGuard` 保护冻结和文件变更，传播注册、恢复及清理失败。已经发出终止请求后无法恢复已终止进程。
5. **冻结后复核。** 先根后子，使用 `NtSuspendProcess`，首次挂起、恢复和终止都要在同一操作句柄上核对创建时间。冻结后重新枚举，要求 PID 与创建时间集合双向一致，再读取日志确认条件仍满足。树变化时先恢复再重试或报错。提前退出必须恢复，部分恢复失败时只重试失败的进程。
6. **终止与切换。** `kill` 不等工作结束。`safe` / `wait` 条件满足后同样用 `TerminateProcess` 强制结束。部分失败只能恢复未终止的进程，不可报告整个 Desktop 已恢复。确认原进程均已退出，检查新 Desktop，入口变更前再复查。发现重启则放弃。切换失败可能留下“Desktop 已停、profile 未变”。仅 `use` 切换成功后按第 7 节尝试重启，其他命令由用户手动重开。

7. 每轮复查从上一份快照消失的进程，按 PID 和创建时间核实退出，包括主进程自行退出的情况。原进程仍存活时立即中止并列出残留 PID，身份无法确认时也要中止，不强杀脱离进程树的进程。

## 5. 日志重放和安全判定

- 只读取默认 `sessions` 树。增量解析明文 JSONL 和所有完整 zstd frame。末帧不完整、尾行无换行、无法解码、缺少必要字段、未知事件或扫描错误均会阻止自动停止和两种等待策略通过。
- 用 Desktop 创建时间的毫秒值作为本次工作起点，不额外计入启动前几秒。旧进程遗留的未闭合记录仅作历史提示。自动恢复会话产生的新活动必须重新计入。
- `tool/call` 必须等匹配的 `tool/result`。不能用回合或步骤切换清空工具调用。未闭合的当前标记被覆盖时按不确定处理。改事件规则时一并检查 `SessionState::apply`、`live_work`、工作汇总、`describe_work` 和测试样例。
- 文件身份改变或截短时从头重放，不能只凭首尾指纹把新文件视为追加。轮询时即使长度和修改时间相同也要核对已读内容的首尾。冻结后从头重放所有日志，防止遗漏只改写中间的事件。保留原有活动状态直到重读成功。已知活动或不确定的日志消失、清空时必须阻断判定，直至恢复、超时或取消。
- 当前进程未结算的后台作业重复注册同一 `jobId` 时按标记被覆盖处理。已知活动或不确定的日志重写后只剩会话头、空白或空帧时按清空处理，保留原状态。首次读到正常会话头不据此判为异常。
- 对照 0.3.0-rc.5 的 v4 事件，已知的消息、请求和元数据记录不清除活动标记。审批、上下文压缩和 PTC 子工具分别按 `id`、`compactionId`、`subCallId` 配对，0.4.0-rc.2 的 `command/run` 与 `command/done` 按 `commandId` 配对。当前未结束项计入 `operations`，同时阻止自动停止、safe 和 wait。不得按命名空间或 `ignorable` 跳过未知事件。
- **safe** 要求没有在途工具、运行中的后台作业、排队消息、未结束的协作操作、不确定会话和扫描警告。允许回合或步骤未结束，终止会丢掉后续内存进度，已落盘的工具结果和文件仍在。
- **wait** 另要求所有回合和步骤已结束。等待期间新增的消息也要计入。
- 以上均为磁盘日志的启发式重放。DSH 升级可能改变事件，完全脱离日志的独立后台子进程无法靠重放跟踪。用户文档须保留这些边界。

## 6. 模块与验证

| 模块 | 职责和重点回归 |
| --- | --- |
| `src/gui/` | GPUI 界面、CLI 子进程通信、取消和结果刷新 |
| `src/main.rs`、`src/util.rs` | clap 命令与别名、状态输出、版本名、路径显示和时间 |
| `src/paths.rs` | 环境变量、活动来源判断、fs2 版本库锁 |
| `src/recycle.rs` | Windows 回收站、调用前取消、回收和还原后文件与 junction 完整性 |
| `src/link.rs`、`src/store.rs` | 链接类型与共享违规、接管、空目录复制、链接重定向、大小写、替换失败和回滚 |
| `src/process.rs`、`src/busy.rs` | 创建时间、父子关系、冻结集合、恢复、取消、超时、冻结后注入新活动 |
| `src/log.rs` | 多帧和尾部、历史状态、事件缺失、日志消失与轮转 |
| `src/plugin.rs`、`plugin/dvm-bridge.mjs` | profile 兼容性与安装回滚，Agent、作业、消息、持久化、撤销和清理 |
| `src/bridge.rs`、`src/bridge/` | 当前用户管道、票据、身份核对、协议状态和异常断开 |
| `tests/cli_switching.rs`、`tests/fake-host.mjs` | Windows CLI、PowerShell 假 Desktop、Node 假 Host、临时 profile 的实际内容与进程存活状态 |

插件单测和假 Host 联测使用 Node.js 24+。使用 Rust stable **1.95+**（edition 2024，锁定的 `sysinfo 0.40.5` 要求 1.95）、MSVC Build Tools 的 C++ 工具链和 Windows SDK。依赖见 `Cargo.toml` 和 `Cargo.lock`，保持精简。修改切换、冻结或日志状态机，以及升级依赖后，都要在 Windows 上跑完整检查。

```powershell
node plugin/dvm-bridge.test.mjs
cargo fmt --check
cargo clippy --locked --features gui --all-targets -- -D warnings
cargo test --locked --features gui
cargo build --locked --release --features gui
```

- 发布产物是 `target\release\dvmUI.exe` 与同目录的 `dvm.exe`。以 `cargo test -- --list` 核对当前平台可用测试，不把其他平台跳过的测试算作通过。
- 常规测试不向系统回收站投放项目。手动运行 `cargo test --locked --bin dvm recycle_and_restore_temp_directory -- --ignored` 仅回收临时测试目录，并立即还原该次调用返回的项目。
- 假 Desktop 测试要同时验证进程、链接和文件内容。冻结后注入活动的测试还要确认假进程恢复执行。失败测试应检查临时路径清理、备份和原目录内容。
- 交叉编译与 Clippy 不能证明 Windows API 行为。无法在 Windows 实测时，明确列出已执行项目和待验证项目，不得把交叉检查报告为实机通过。
- 提交前核对 README 与本文件的行为、命令和限制一致，确认未引入真实 profile 访问、未遗留测试链接，且分支范围正确。

### Windows 发布

推送 `main` 或手动运行 `.github/workflows/windows.yml` 会在 Windows x64 上检查、测试、构建并生成构建附件。发布前同步修改 `Cargo.toml` 与 `Cargo.lock` 中 dvm 的版本号，确认目标提交的 Windows 检查通过后，再推送对应的附注标签（例如 `v0.1.2`）。标签附注用作发布说明，只列已交付内容。推送版本标签会重新校验版本并构建，通过后自动创建 GitHub Release，上传 `dvmUI.exe`、`dvm.exe` 和各自的 `.sha256`。发布后核对附件与摘要。

## 7. Desktop 协作插件、连接桥与切换后重启

本节描述当前源码，未包含在 v0.1.2 发布版中。已对照官方 Windows x64 Desktop 0.3.0-rc.5 随附的 app-boot、Cordis 4.2.1、Agent、Jobs 和会话持久化实现。升级时先核对发行包，不能仅凭上游开发分支确认兼容。Linux 走第 8 节的日志停止流程。

### 安装与卸载（Windows）

- `init` / `adopt` 在停止前检查真实目录的 `package.json`。仅当 `dsh.profile.bundles` 同时含 `@deepseek-ai/dsh-base` 和 `@deepseek-ai/dsh-desktop-host` 时预检并自动安装。未识别时保留接管能力并提示跳过。确认停止并接管成功后再安装，插件安装失败单独说明已接管的版本。
- 版本库锁和 Ctrl+C 保护覆盖插件变更。独立安装和移除要求先完全退出 Desktop。在真实版本根目录写入内嵌的 `dvm-bridge.mjs`，通过 `cordis.patch.yml` 的相对路径加载，下次启动生效。支持缺失、模板空列表和能无损追加的块列表。拒绝链接、YAML 别名、配置冲突和修改过的插件。单文件同目录暂存发布，第二步失败回滚第一步。移除保留用户配置。克隆后与 `status` 核对脚本及加载项，不能据此推断插件已运行。

### 协作等待

1. 仅 `use` / `switch` 在 Desktop 运行且显式或交互选择 `safe` / `wait` 时要求插件，即使初判空闲也要握手。无显式策略且日志确认空闲时仍执行第 4 节自动停止。`kill`、接管及复制沿用外部停止流程。
2. CLI 选择唯一的 Desktop Host，独占当前用户可访问且拒绝远程连接的 Windows 命名管道 `\\.\pipe\dvm-bridge-v1-<Host PID>`。独占创建 `$DSH_HOME/.dvm-bridge-<Host PID>.ticket`，写入随机请求 ID，随句柄关闭删除。插件每 500 ms 检查票据，只有收到合法请求才启用等待。核对管道客户端 PID、创建时间、原进程树、协议版本、请求 ID、真实 home 和活动 profile。握手最多 5 秒，受总期限约束。
3. UTF-8 JSONL 每行最多 16 KiB。每个连接一次 `WAIT`，回复 `HELLO` 后可反复 `READY` / `REVOKE`。`ERROR`、错序、旧请求、断开、Host 更换或持久化失败时取消，不降级。CLI 等待时提示 Ctrl+C，无二次确认。管道检查间隔最多 50 ms，收到就绪提前复查日志。
4. 插件订阅生命周期、状态、消息、会话和作业事件，枚举已有 Agent，核对所有会话、已见 owner 与无归属作业、两类 inbox。`safe` 只在其余 Agent 空闲且未领取待处理消息时暂缓最后一个运行者的 `agent/pre-step`。`wait` 要求全部空闲。两者都用 `runMaintenance` 同步保持空闲 Agent。会话和持久化服务均排空后再复查并通知。新工作撤销就绪并释放保持，断连、超时、取消和卸载清理监听器。
5. 插件就绪不替代日志判定。冻结后重放日志并再次检查管道、身份、期限和取消。日志阻塞时释放保持再试。仍按第 4 节确认退出、切换、校验及回滚。强制关闭正在冻结进程的 CLI 仍可能留下挂起的进程。
6. 仅本次 `use` 确实结束 Desktop 且切换成功后，复核入口和进程，再用已核实且锁定的主程序路径启动，保留 `DSH_HOME`，不重放旧参数。测试 marker、原本关闭、已激活、路径不明、切换失败或 `--no-restart` 时不启动。启动失败保留新入口，分别报告已切换版本与启动错误。

### 验收

隔离 profile 和假 Host 要覆盖实际管道、错误实例、旧通知、多个 Agent、维护期间的新消息、断开、取消、持久化异常和重启失败。核对发行包接口、运行 Node 假 Host 和 MSVC 交叉检查均不能替代 Windows 上的完整验证。

## 8. Linux AppImage 开发验证

本机 Ubuntu x86_64 通过 Gear Lever 管理 DeepSeek Harness Desktop `0.4.0-rc.2`。应用的启动链接为 `${XDG_DATA_HOME:-$HOME/.local/share}/deepseek-harness/launch`，本机指向 `$HOME/AppImages/deepseek_harness.appimage`。dvm 按此顺序查找，也接受 `DVM_DSH_EXE` 指定的绝对路径。Gear Lever 自定义目录且没有启动链接时，在启动 CLI 或 GUI 前设置该变量。

- `DSH_HOME` 默认 `$HOME/.dsh`，版本库默认为其中的 `dvm`。已有的 `profiles/desktop` 接管后成为目录符号链接。实际文件路径按 Linux 大小写规则比较，活动版本名比较沿用第 2 节。创建和重命名拒绝占用只在 ASCII 大小写上有区别的已有名称。
- `status` 显示启动路径和进程。dvm 结合启动文件与 Desktop Host 的 `APPDIR`、`APPIMAGE` 识别挂载目录中的 `deepseek-harness` 根进程。Chromium 子进程与 Host 归入同棵进程树，独立 FUSE 挂载进程由 AppImage 运行时清理。路径、身份、进程树或 `DSH_HOME` 无法核实时中止。发现不同实例时先手动退出多余实例。
- 停止时用 `/proc` 的启动时钟计数确认身份，以 pidfd 发送 `SIGSTOP`、`SIGCONT`、`SIGKILL`，需要 Linux 5.3+。发出终止前确认线程已挂起，并执行第 5 节的冻结后日志复核。`safe`、`wait` 由磁盘日志判定。Linux 的 `init` 不安装协作插件。
- 只有 `use` 实际结束进程并切换成功后尝试重开 Desktop，使用切换前核实的 AppImage 路径，保留 `DSH_HOME`，不重放旧参数。启动文件或链接已变更会拒绝重启。`--no-restart` 保持退出。
- `remove` 在锁内复核非活动版本，再用 `gio trash` 移入桌面回收站。需要终端确认或 `--yes`。开始前可取消，开始后等待 GIO 返回。回收失败时报错并保留手动检查路径。还原前确认原位置没有同名目录。
- 测试用临时 `DSH_HOME`、唯一的测试 marker 和假 Desktop。回收测试同时隔离 `HOME` 和 `XDG_DATA_HOME`。本机真实安装仅运行只读 `dvm status`。

在 Ubuntu 上构建 GUI 需要 C/C++ 工具链、`pkg-config`、`libfontconfig1-dev`、`libfreetype-dev`、`libxcb1-dev`、`libxkbcommon-dev`、`libxkbcommon-x11-dev` 和 `libwayland-dev`。运行 GUI 需要 Wayland 或 X11 会话与可用的 Vulkan 驱动。回收需要提供 `gio` 的 `libglib2.0-bin`。CLI 可独立构建。

```sh
cargo build --locked --release --features gui
cargo clippy --locked --features gui --all-targets -- -D warnings
cargo test --locked --features gui
./target/release/dvm status
./target/release/dvmUI
```

两个 Linux 可执行文件名为 `dvm` 和 `dvmUI`，图形界面从同一目录读取 CLI。在独立终端确认 `dvm status` 显示正确路径。完全退出 Desktop 后可用 `dvm init` 接管，再使用 `dvm new`、`dvm create` 和 `dvm use`。手动还原普通目录时，先完全退出 Desktop 并核对要保留的版本，只用 `unlink` 移除已核实的 `profiles/desktop` 符号链接，再用 `mv` 将该版本移回入口路径。移动后调整内部绝对链接。
