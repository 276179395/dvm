# AGENTS.md

本文件面向在此仓库中工作的编码代理和贡献者。面向用户的安装、命令教程在 [README.md](README.md)；这里记录软件边界、架构、必须保持的不变量和验证方法。**改变行为、命令或限制时，同时更新两份文档。**

## 分支

- `main` 只保留 Windows 实现，面向用户发布。
- `dev` 是 Windows / Unix 混合开发分支，包含尚未在 Unix 构建、实测的 `cfg(unix)` 路径（symlink、`SIGSTOP` 等）。Unix 相关说明只放在 AGENTS.md，不要写进 README 等面向用户的文档。
- Windows 通用修复应同步回 `main`；Unix 专用改动只提交到 `dev`，不要合回 `main`。

## 定位与硬约束

- dvm 是外部的 Rust 命令行工具，对官方 DeepSeek Harness Desktop 的固定 profile 路径做目录链接切换，行为参考 nvm / pyenv：版本库、当前版本链接、切换前处理运行中的进程。
- 项目以 MIT 许可证发布；修改或分发时保留 `LICENSE` 中的版权与许可声明。
- 它不修改 DSH 本体，也不是 DSH 官方功能。不要为了这个工具去改动 DSH 安装目录；它只依赖 Desktop 读取 `$DSH_HOME/profiles/desktop` 以及可观察的磁盘日志。
- **Windows 10/11 x64 + MSVC 是主要且唯一实测过的平台。** `cfg(unix)` 分支保留了 symlink、`SIGSTOP` 等实现，但没有在 Unix 上构建、实测，不要在文档中把它们写成已验证。
- 用户可见文案和文档以中文为主。CLI 的 `--help`、报错、交互提示是用户界面，改错误文案时保持可操作。
- 只管理 **Desktop** 的 profile。`dsh --profile web` 或其他 profile 名启动的是别的实例，与本工具无关。
- **测试绝不能操作真实的 `%USERPROFILE%\.dsh`，也不能结束真实的 DSH Desktop。** 所有会改动文件的测试使用 `tempfile` 提供的临时 `DSH_HOME`；端到端测试用 `DVM_DSH_CMDLINE_MARKER` 启动假 Desktop。对真实安装最多手动运行只读的 `dvm status` 做诊断。尤其本仓库的 agent 常常就运行在待切换的 Desktop 进程树内。
- 不要为了让测试更快或“看起来安全”而放宽状态判定。`safe` / `wait` 宁可多等，也不能在无法确定时误杀。外部工具没有事务性 checkpoint 能力，不要在文档或输出里暗示有。

## 默认路径与数据模型

```text
$DSH_HOME/                         默认 %USERPROFILE%\.dsh（Unix: $HOME/.dsh）
  profiles/desktop                 ← DSH 固定读取的入口；受管后是 junction / symlink
  dvm/                             $DVM_HOME，默认在 DSH_HOME 下
    versions/<name>/               版本的真实目录
    lock                           跨进程版本库锁（fs2）
  sessions/**/session.v4.jsonl*    DSH 写；dvm 只读
```

- `DSH_HOME`、`DVM_HOME` 的发现和环境变量覆盖在 `src/paths.rs`；路径统一显示时去掉 Windows `\\?\` 前缀。
- 不存在版本元数据库：版本就是 `versions` 下的真实目录，状态从文件系统、链接和环境推导。
- 版本名由 `util::validate_name` 校验：1–80 字符，ASCII 字母或数字开头，仅含 ASCII 字母、数字、`-`、`_`、`.`，不以 `.` 结尾，拒绝 Windows 保留设备名。不要绕过它构造路径。
- Windows 用 NTFS junction（`junction::create`），无需管理员权限或开发者模式；Unix 用 `std::os::unix::fs::symlink`。

## 命令语义

| 命令（别名） | 必须保持的语义 |
| --- | --- |
| `init [NAME]` / `adopt NAME` | 只接管**未被管理且真实存在**的 `desktop` 目录，默认名 `default`。将真实目录移入版本库，在原位置创建指向它的链接。目录不存在、已是链接或是未知状态时报错，不要猜测或覆盖。Desktop 在运行时走 `ensure_desktop_stopped`。 |
| `use NAME` / `switch NAME` | 检查目标存在、当前状态合法、Desktop 是否运行后切换链接。已经激活是无操作。版本不存在等错误必须先于停止 Desktop 报出。只切链接，不启动 Desktop。 |
| `create NAME [--from NAME_OR_PATH]` / `clone` | 复制一个新版本，**不激活**。省略来源用当前 profile。仅当来源位于当前活动 profile 内时才需要停止 Desktop；从非活动版本复制不能去停它。 |
| `list` / `ls`、`current` / `cur`、`status` / `st` | 只读。`list` 还要能显示未管理真实目录、悬空或未知链接等异常状态。 |
| `rename OLD NEW` | 只重命名未激活版本。 |
| `remove NAME` / `rm` | 只删除未激活版本。交互确认；非交互要 `--yes`/`-y`。 |

- `init`、`adopt`、`use`、`create` 共享 `--on-busy <kill|safe|wait>`、`--timeout <秒>`、`--poll-ms <毫秒>`（默认 50，范围 20–5000）。选项解析在 `src/main.rs`，共享停止逻辑在 `src/busy.rs`。
- 同一版本库的修改通过 `$DVM_HOME/lock` 串行化。执行一个新的文件系统操作前，先考虑它是否应经过版本的校验、准备、切换和回滚流程，不要只在 `main.rs` 里拼路径。
- 如果已经结束了 Desktop，但随后替换链接失败，现有实现可能留下“Desktop 已停、profile 未变”的结果，并尝试恢复旧链接。不要把它描述成整个命令原子生效。

## 文件系统不变量（高优先级）

- **切换入口只能用 `src/link.rs` 的辅助函数。** 本地 `LinkState` 区分 `Missing`、`RealDir`、`DirLink`、`OtherLink`、`Other`。移除目录链接只删除链接本身，绝不碰目标：
  - Windows 上 `fs::remove_dir(link)` 删除 junction / 目录 symlink 本身。
  - 不要使用 `junction::delete`：它只清 reparse point，会留下一个空目录。
  - 不要把 `remove_dir_all` 用在一个可能是链接的路径上；目标目录才可以递归删除。
- **检查链接不要用 `junction::exists` / `get_target`。** junction 2.1.0 的 `open_reparse_point` 用 share mode 0 打开重解析点；真实 Desktop 打开 profile 时会触发 `os error 32`（“另一个程序正在使用此文件，进程无法访问”）。现在用 `fs::symlink_metadata` 的 `file_type().is_symlink()` 和 `fs::read_link`，Windows 上 junction 与目录 symlink 都能识别。`src/link.rs` 有一个用独占句柄复现该场景的 Windows 回归测试，不要删或改回旧 API。
- 切换时先准备临时 junction，把旧链接让开，再把临时链接改名到 `profiles/desktop`；失败要尝试恢复旧链接。临时名字留在 profiles 同目录，便于最终改名；测试/手工探针留下的临时链接要清理。
- `init` 同卷时移动目录；跨卷时先复制，再切换链接，最后删除原目录的备份。`create` / 跨卷复制要保留目录链接，并把**指向源版本内部**的链接改指向副本内的对应位置，使副本不依赖源版本继续存在；指向外部的链接保持原目标。Windows 上没有权限创建文件符号链接时现有实现会退回复制文件内容。改复制逻辑时用带链接的 fixture 验证，不能假设普通递归复制足够。
- 所有删除、改名、切换路径操作都先检查目标属于预期位置；不要接受版本名里的路径分隔符。保留现有的回滚/清理结构，新增临时目录时也确保失败路径会清理且不误删用户内容。

## 进程与任务安全的顺序

1. **识别**：`src/process.rs` 根据 `DVM_DSH_EXE`（或默认安装路径）匹配 Desktop 可执行文件，并用 `dsh-desktop-host` 命令行特征辅助发现进程树。`DVM_DSH_CMDLINE_MARKER` 是测试/开发专用的完全替代识别，不要用于日常。无法识别时会漏掉 Desktop，因此未知安装位置需靠环境变量；不要把猜测改成盲目结束其它进程。
2. **自己是否在树内**：如果当前 dvm 是 DSH 进程树的后代，切换会先杀掉自己，必须在改动前拒绝。不要删除这个检查。
3. **决定 busy 策略**：`ensure_desktop_stopped` 只有在 Desktop 未运行，或日志确认没有活动工作且状态明确时才不提问地结束它。有活动工作或状态不确定时，交互终端三选一；非交互必须显式 `--on-busy`，否则返回错误、不杀进程、不改 profile。不能静默 `kill`。
4. **先冻结再复核**：`safe`/`wait` 的条件满足后，先挂起整个进程树（Windows `NtSuspendProcess`；Unix `SIGSTOP`），重新枚举并读取日志，确认仍满足、仍是刚冻结的那一批 PID，再直接终止整树。不是优雅关闭：`safe` 可能停在回合中间，必须保证后续步骤不再跑。保持 PID 复用防护、部分失败处理；任何提前返回都要恢复误冻结的进程。
5. **杀后确认再动链接**：等所有相关 PID 消失，并确认没有新的 Desktop 出现，才替换链接。结束进程之后、真正切换之前，用户仍可能手动启动 Desktop；现有实现检测到新进程会报错放弃。不存在阻止 Desktop 启动的文件系统锁，不要承诺这个窗口是原子的。
6. **等待的取消与超时**：`--timeout` 只用于 `safe`/`wait`；超时、无 TTY、无效输入或 `Ctrl+C` 都取消且不改 profile。处理 `ctrlc` 注册/恢复的正反路径，不要吞掉恢复错误。`README.md` 中不得把 timeout 写成“已杀之后还能恢复 Desktop”。
7. `kill` 立即终止整棵 Desktop 进程树；`use` 永远不会自动启动 Desktop。切换完成后应由用户手动重开。

### 日志重放：safe / wait 的精确含义

- 来源是 `$DSH_HOME/sessions/**/session.v4.jsonl*`，实现通过 `zstd` / `zstd-safe` 读取 **多 frame** zstd 和明文 JSONL。历史 bug：只解码第一个 zstd frame 会漏事件；测试 fixture 包含多 frame。读取必须允许文件追加/轮转，并保守处理最后一行不完整。
- 只把**本次 Desktop 进程启动之后**的事件算作当前工作；旧进程遗留的未闭合回合不算活动工作，`status` 可以提示 stale 状态。之后 DSH 自动恢复旧会话会产生新事件并重新计入。不要把旧未闭合记录当成本次必须等待的回合，也不要从此完全忽略新事件。
- `safe` 条件：没有在途工具调用、运行中的后台作业、排队消息，所有相关日志状态可确定、无阻断性警告。**仍允许有未闭合的回合或步骤**：它可能停在工具完成与下一步之间，不代表任务完成。结束进程会丢掉该回合之后的内存中进度；已经落盘的工具结果和文件仍在。
- `wait` 条件：当前所有回合、步骤、工具调用、后台作业、排队消息都结束，且没有不确定状态。等待过程中新消息会延长等待。
- 日志打了一半、无法解码、未知的新事件组合等不确定状态，不能被当成“空闲”或忽略：`safe`/`wait` 不满足，除非状态恢复、用户取消或超时。只有确认无当前活动且状态确定时才自动停止。
- 这是对 DSH 磁盘日志的启发式重放，不是 DSH 提供的暂停、排空、checkpoint API。DSH 升级改变事件会让 dvm 更保守，需要适配。只扫描默认 sessions 位置；不跟踪完全脱离日志的独立后台子进程。用户文档必须保留这些边界。

## 模块地图

| 文件 | 职责 | 修改时重点看 |
| --- | --- | --- |
| `src/main.rs` | clap 子命令、交互提示的入口、`status` 输出 | 选项/输出变化同步帮助、`README.md` |
| `src/paths.rs` | DSH/DVM 路径发现、环境变量、跨进程文件锁 | 不要改变受管路径的默认含义 |
| `src/link.rs` | 创建/检查/删除 Windows junction（Unix symlink） | 共享违规回归测试、绝不动目标 |
| `src/store.rs` | 接管、复制、切换、重命名、删除、回滚 | 链接保留/重定向、回滚清理 |
| `src/process.rs` | DSH 进程树识别，整树挂起/恢复/终止，PID 复用与部分失败 | 恢复路径、不误杀、树变化重试 |
| `src/log.rs` | 增量读取 zstd 多 frame / 明文 JSONL，重放事件，计算 safe/wait | 不完整行、未知事件保守处理、多 frame fixture |
| `src/busy.rs` | 交互选择、等待循环、超时/取消、冻结后二次确认 | 所有取消/失败分支不误杀、不误改 |
| `src/util.rs` | 版本名校验、路径显示、时间 | 名称安全 |
| `tests/cli_switching.rs` | Windows 端到端测试 | 临时 DSH_HOME、假 Desktop、真实驱动 CLI |

依赖（见 `Cargo.toml` / `Cargo.lock`）：clap 4、ctrlc、fs2、junction、serde_json、sysinfo、zstd/zstd-safe；Unix 额外 libc；dev 用 tempfile。保持依赖精简，升级依赖后跑完整检查。

## 构建与验证

前置：Rust stable，**Rust 1.88+、edition 2024**（实测 rustc 1.100.0）；Windows 上还要 MSVC Build Tools 的 C++ 工具链和 Windows SDK。产物是 `target\release\dvm.exe`。

```powershell
cargo fmt --check
cargo clippy --all-targets -- -D warnings
cargo test
cargo build --release
```

上次交付验证：18 个单元测试 + 5 个端到端测试全部通过，fmt 与严格 clippy 无告警。`cargo test` 默认会编译测试需要的二进制；需要给用户可运行的产物时再执行 release 构建。任何改变切换、进程冻结或日志状态机的改动都必须重跑，不能只靠 `cargo check`。

测试分布：

- `src/` 内单元测试覆盖路径/名称校验、链接检查（包括 profile 被独占打开时 `inspect` 仍成功）、接管/复制/切换/删除与回滚、日志状态机（多 frame zstd、不完整行、缺失日志）。有的 store 测试在 Windows 上创建 junction，按平台门控。
- `tests/cli_switching.rs` 是 Windows 端到端测试：用 `DVM_DSH_CMDLINE_MARKER` 启动无关的 `powershell.exe Start-Sleep` 冒充 Desktop，构造多 frame session 日志，驱动 `dvm use --on-busy kill|safe|wait`，验证等待、冻结后二次确认、非交互拒绝、空闲自动停止、profile 内容确实切换。
- 测试全部用临时 `DSH_HOME`；不要为了测试方便改真实 profile 或启动真实 Desktop。`dvm status` 对真实使用中 Desktop 的只读检查是人工验证项，不属于自动测试。

## 常见陷阱与改动指引

- 改 CLI 选项：先改 `main.rs` 的 clap 定义及共享的 `StopOptions`，再改调用链；补一个端到端或单元回归；同步 `README.md` 的命令表和本文件语义表。
- 改日志事件：在 `log.rs` 的事件重放与 `describe_work` 中同时处理，更新多 frame/不完整/未知事件的单测和 E2E fixture。不要用全局“看到 turn 结束就是空闲”的快路径替代保守状态机。
- 改进程处理：保留冻结后复核、禁止杀自己、等待 PID 消失、PID 复用保护。相关 Windows API 行为难以在 Unix 上测试，不能因 clippy/编译通过就认为安全。
- 改链接/切换：保留临时链接、失败回滚、新 Desktop 检测；绝不对可能是链接的路径递归删除。写一个假的切换失败测试比口头保证可靠。
- `src/store.rs`、`src/log.rs` 中有较多过程测试辅助代码，注意生产逻辑与测试用辅助不要互相破坏。
- 文档分工：`README.md` 是用户教程（二进制安装与 PATH、`init` → `create` → `use` 流程、三种 busy 模式、常见问题、还原、Rust 构建）；`AGENTS.md` 是这份工程约束。不要把本文件的不变量全量灌回 README，也不要把用户教程删成只有模块表。

完成前的最小清单：代码和测试改动完成 → `cargo fmt --check` → 严格 clippy → `cargo test` → `cargo build --release` → 若改过行为/命令/路径，核对 README 与 AGENTS 中的说明和限制仍然准确。
