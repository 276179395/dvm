# 使用教程

`dvm` 用来给官方 DeepSeek Harness Desktop 切换 **profile**。一个 profile 保存一套 Desktop 插件、设置和 patch。dvm 把真实的 profile 目录收进自己的版本库，再让固定路径 `$DSH_HOME/profiles/desktop` 指向版本库中的某一个版本；切换版本时，只更换这个目录链接。

它的用法类似 nvm / pyenv：安装多个版本，选一个作为当前版本。区别是 dvm 管理的是 Desktop profile 目录，不负责安装或升级 DSH 本体。dvm 不是 DSH 官方组件，不修改 DSH 程序。

> 本文对应当前源码。已发布的 v0.1.2 不包含 `new`、协作插件和自动重启。使用这些功能请按第 6 节构建，或通过 `dvm --help` 确认下载的版本支持相应命令。
>
> 目前仅支持 **Windows 10/11 x64**，使用 NTFS junction，不需要管理员权限或开发者模式。

## 1. 用现成的 dvm.exe

### 1.1 准备

你需要：

- 已安装并至少启动过一次官方 DSH Desktop，这样 profile 目录已经存在。
- 从 [GitHub Releases](https://github.com/276179395/dvm/releases/latest) 下载的 `dvm.exe`；也可以按[第 6 节](#6-用-rust-从源码构建)自行构建。
- 一个**独立于 DSH Desktop 的终端**，例如 Windows Terminal、PowerShell 或 cmd。不要在 DSH 自己的终端或工具里运行切换命令：dvm 会先结束整个 DSH 进程树，如果在树内运行就会先杀掉自己，因此它会直接拒绝。

以下示例假设 `dvm` 已经可以直接调用。如果还没有加入 `PATH`，请把 `dvm` 换成实际的 `dvm.exe` 路径。例如从 Release 下载后放到 `C:\path\to\dvm`，就在该目录中运行：

```powershell
cd C:\path\to\dvm
.\dvm.exe --version
.\dvm.exe status
```

如果希望以后直接输入 `dvm`，可以把 `dvm.exe` 放到 `%USERPROFILE%\bin` 并把这个目录加入用户环境变量。下面把 `dvm` 换成实际路径：Release 下载的 `dvm.exe`，或从源码构建的 `target\release\dvm.exe`。这段只需执行一次，然后打开新终端：

```powershell
$dvm = 'C:\path\to\dvm.exe'
$dvmDir = Join-Path $env:USERPROFILE 'bin'
New-Item -ItemType Directory -Force -Path $dvmDir | Out-Null
Copy-Item $dvm (Join-Path $dvmDir 'dvm.exe') -Force

$userPath = [Environment]::GetEnvironmentVariable('Path', 'User')
if (($userPath -split ';') -notcontains $dvmDir) {
    [Environment]::SetEnvironmentVariable('Path', "$dvmDir;$userPath", 'User')
}
```

`dvm status` 是只读的：它显示采用的 DSH 数据目录、Desktop profile 路径、检测到的 Desktop 进程，以及各会话当前被判定的工作状态。先确认前两项是你预期的位置；如果 dvm 没有发现正在运行的 Desktop，或者你用的是便携版，请看[路径和环境变量](#4-路径和环境变量)。

### 1.2 接管当前 profile：`init`

第一次使用要先把现有 profile 交给 dvm 管理。最简单的是先保存好任务、完全退出 Desktop，然后在独立终端运行：

```powershell
dvm init default
```

这一步会把现有的真实 `desktop` 目录**移动**到 `%USERPROFILE%\.dsh\dvm\versions\default`，并让原来的 `profiles\desktop` 变成指向它的 junction。`default` 只是给这个初始版本起的名字，可以换成其他合法名称：

- 名称以 ASCII 字母或数字开头，最长 80 个字符；
- 只能包含 ASCII 字母、数字、`-`、`_`、`.`；
- 不能以 `.` 结尾，也不能是 `CON`、`NUL`、`COM1` 这类 Windows 保留名。

版本名按 Windows 默认规则忽略 ASCII 大小写。例如当前为 `work` 时，`use WORK` 无需切换，`remove WORK` 和 `rename WORK other` 都会被拒绝。

如果运行 `init` 时 Desktop 还开着，dvm 会先检查任务状态；日志确认空闲且状态明确时会直接结束 Desktop，有活动任务或无法确认时会让你选择处理方式（见[Desktop 正在运行怎么办](#3-desktop-正在运行怎么办)）。完成后重新打开 Desktop，应该仍是原来的环境。

```powershell
dvm list       # 应看到 * default
dvm current    # 输出 default
```

`init` 不是备份命令：它接管的是当前唯一的真实目录。若需要保留一份独立副本，接管后用 `dvm create`。

### 1.3 创建空白版本或复制已有版本

**从空白开始用 `new`。** 例如，创建一个名为 `fresh` 的版本。

```powershell
dvm new fresh
dvm use fresh
```

`new` 只创建一个空目录，不复制任何插件、设置、API 地址或密钥，也不安装 `dvm-bridge`。它不会停止 Desktop 或切换当前版本。名字已被占用，或创建后会使入口的悬空链接生效时，命令会拒绝创建。

切换后，Desktop 首次启动时会[初始化所需文件](https://github.com/deepseek-ai/deepseek-harness/blob/master/apps/desktop/README.md)。**全局 API 配置仍然共享**，包括 [DSH 的凭据文件和环境变量](https://github.com/deepseek-ai/deepseek-harness/blob/master/packages/credentials/credentials-local/README.md)。新版本仍可能使用已有的全局密钥。

要从空白版本切回其他版本，可以先完全退出 Desktop，再运行 `dvm use default`。如需在 Desktop 运行时使用 `safe` 或 `wait`，请在首次启动初始化后完全退出 Desktop，执行 `dvm plugin install fresh`，再打开 Desktop。

**需要保留已有插件和设置时用 `create`。**

```powershell
# 从 default 复制出一个独立版本 work；新版本不会自动激活
dvm create work --from default

# 把 desktop 链接切到 work
dvm use work
```

从活动版本复制时，`create` 会先停止 Desktop，完成后不会重开。如果再运行 `use` 时 Desktop 已经关闭，它将保持关闭。若由 `use` 停止 Desktop，切换成功后默认尝试重新打开。

`work` 有自己的 profile 目录。用 `dvm create` 克隆时，`node_modules` 中的目录链接会保留，指向源目录内部的链接会改指副本中的对应位置。接管和重命名时，dvm 也会更新指向原目录内部的绝对链接。外部目录链接仍指向原目标，两个版本可能共享这些目录。

确认新版本可用后再切回去：

```powershell
dvm use default
# 原本未运行时，手动打开 Desktop
```

### 1.4 日常命令

| 命令 | 作用 |
| --- | --- |
| `dvm init [名字]` / `dvm adopt <名字>` | 接管尚未受管的真实 `desktop` 目录；名字默认 `default`。已经是链接或不存在时报错。 |
| `dvm use <名字>` / `dvm switch <名字>` | 把 `desktop` 链接切到已有版本。版本不存在等错误会在结束 Desktop **之前**检查；已激活时是无操作。默认尝试重开本次结束的 Desktop。加 `--no-restart` 可保持关闭。 |
| `dvm new <名字>` | 创建空白版本，不复制插件、设置或密钥，不停止 Desktop，不激活。保留全局配置。 |
| `dvm create <名字> [--from <来源>]` / `dvm clone ...` | 从当前 profile 或指定来源复制一个新版本；来源可以是版本名，也可以是路径。新版本不会自动激活。 |
| `dvm plugin install <名字>` / `dvm plugin remove <名字>` | 安装或移除指定版本的协作插件。先完全退出 Desktop。 |
| `dvm list` / `dvm ls` | 列出所有版本，`*` 标出当前版本；未接管的真实目录、悬空或未知链接也会显示。 |
| `dvm current` / `dvm cur` | 输出当前版本名。 |
| `dvm status` / `dvm st` | 只读检查路径、当前版本插件文件、Desktop 进程树和日志状态，不结束任何进程。 |
| `dvm rename <旧名> <新名>` | 重命名未激活的版本，并更新版本内部的绝对链接。 |
| `dvm remove <名字>` / `dvm rm <名字>` | 删除未激活的版本目录。会要求确认；非交互场景要加 `--yes`。删除不可恢复。 |

所有命令都可以加 `--help` 查看内置帮助，例如 `dvm use --help`。

### 1.5 协作插件 dvm-bridge

`init` / `adopt` 会检查 profile 的 `package.json` 是否包含官方 `@deepseek-ai/dsh-base` 和 `@deepseek-ai/dsh-desktop-host` 两个 bundle。兼容时，在 Desktop 退出且接管成功后安装内置的 `dvm-bridge.mjs`，在同目录 `cordis.patch.yml` 中加入相对加载项。下次启动该版本时生效。无需另装 Node 或常驻服务。未识别的目录跳过安装。接管后安装失败时，版本仍已接管，可单独补装。

已有版本可以分别管理插件。先完全退出 Desktop，然后运行需要的命令。

```powershell
dvm plugin install default
dvm plugin install work
dvm status                    # 显示当前版本的安装情况
dvm plugin remove work        # 仅在需要卸载时运行
```

- `create` 会随版本复制插件并核对副本的脚本和相对加载项。复制与 `status` 仅检查文件，运行时连接要等切换时核实。
- 支持缺失的 patch、官方空列表 `[]` 和可无损编辑的顶层 YAML 块列表。遇到 YAML 别名、同名冲突、链接、损坏配置或修改过的脚本会拒绝覆盖。请先备份并核对这两个文件。更新 dvm 前可用原版本的 dvm 移除旧插件，再用新版本安装。
- 接口按官方 Windows Desktop 0.3.0-rc.5 随附包核对。其他版本可能无法加载或握手。切换前请保存重要工作。

## 2. 版本库在哪里

默认布局如下，箭头表示目录链接，不是复制：

```text
%USERPROFILE%\.dsh\
  profiles\
    desktop  ────────►  dvm\versions\work\
  dvm\
    versions\
      default\              真实的 profile 目录
      work\                 由 dvm create 复制出的真实目录
    lock                    防止两个 dvm 同时修改版本库
  sessions\                 由 DSH 写入；dvm 只读取它来判断任务状态
```

- `init` 建立入口链接，`use` 更换链接。`new` 创建空目录，`create` 复制已有目录，两者都不改变当前入口。
- `rename`、`remove` 不允许作用于当前激活的版本。想删除 `work`，先 `dvm use default` 或另一个版本。
- 切换后已经在内存中的旧 Desktop 进程不会热更新；请等待命令完成，按终端提示确认是否需要手动打开 Desktop。

## 3. Desktop 正在运行怎么办

当操作需要改动当前正被 Desktop 使用的 profile 时——`use`、`init`/`adopt`，以及从活动 profile 内取源的 `create`——dvm 会先检查 Desktop 和任务状态：

- **Desktop 没在运行**：直接操作。
- **在运行，未指定策略且日志确认空闲**：不提问，直接结束整个 Desktop 进程树再操作。
- **自动判定空闲后、真正结束前状态变了**：如果出现新活动或日志变得不确定，又没有显式 `--on-busy`，dvm 会恢复进程并报错，profile 保持不变。
- **有活动任务，或状态无法确定**：交互终端会显示三个选择；非交互环境必须用 `--on-busy` 明确指定，否则报错，不结束进程也不改 profile。

三个选择的区别：

| 选择 | 等什么 | 代价 |
| --- | --- | --- |
| `kill` | 不等，立刻结束整个 Desktop 进程树 | 正在生成的回答、工具调用、后台作业和排队消息都会丢失。 |
| `safe` | 没有在途工具、后台作业、排队消息、待审批事项或上下文压缩，日志状态确定。`use` 还要求插件确认步骤边界或所有 Agent 空闲 | 可能在回合中途结束。它**不是**事务性 checkpoint：回合可能没有结束，之后的内存中进度会丢；已经落盘的文件和工具结果仍在。 |
| `wait` | 在 `safe` 的基础上等待所有回合和步骤结束。`use` 还要求插件确认所有 Agent 空闲 | 最不容易打断任务，但可能要等很久；期间又发新消息会延长等待。 |

**运行中的 Desktop 使用 `use` / `switch` 的 `safe` 或 `wait` 时，当前版本必须已加载 dvm-bridge**，即使日志看起来空闲也要握手。插件检查 Agent、作业和消息，在合适的执行边界短暂暂停并确认会话写入完成。新工作会使就绪失效，等待期间无需再次确认。`kill`、未指定策略时的日志空闲自动停止，以及首次接管和复制仍使用原来的外部停止流程。

三种策略最终都强制结束进程树。只有本次 `use` 实际停止了 Desktop、切换成功且能核实原主程序路径时，才默认请求重启。启动时使用同一 `DSH_HOME`，不重放原命令行参数。可加 `--no-restart` 保持关闭。原本未运行、已激活、启动路径不确定或切换失败时不自动启动。`init`、`adopt` 和 `create` 完成后如有需要请手动打开。

交互提示接受 `1`/`2`/`3` 或 `kill`/`safe`/`wait`。输入无效或直接回车会取消操作。非交互使用时：

```powershell
dvm use work --on-busy kill

dvm use work --on-busy safe --poll-ms 100 --no-restart
dvm use work --on-busy wait --timeout 1800

# init、adopt、create 也接受同一组选项
dvm init default --on-busy wait --timeout 600
```

- `--timeout <秒>` 只对 `safe`/`wait` 生效。等待到期后，dvm 不会开始终止进程或改动 profile。如果已经挂起进程，会先尝试恢复。终止请求发出后的退出确认不计入等待超时。
- `--poll-ms <毫秒>` 调整日志轮询间隔，默认 50，允许 20–5000。插件就绪会提前触发复查。
- 等待时终端会打印状态。要取消请按 `Ctrl+C`；不要直接关闭终端或强杀 dvm 进程。取消后 profile 不变。

### 这些判定有多可靠

dvm 重放 `$DSH_HOME/sessions` 的磁盘日志。协作等待还通过当前用户专用的本地命名管道核对 Host、活动 profile 与一次性请求。临时票据 `$DSH_HOME/.dvm-bridge-<Host PID>.ticket` 随请求关闭而清理。插件就绪和日志复核都通过才会停止。**判断仍有局限，停止、切换和重启不能作为一个事务执行。**


- 自动停止、`safe` 和 `wait` 在挂起 Desktop 后会从头复核日志，以免漏掉文件大小和修改时间都没变的改写。日志很多时，Desktop 可能会暂停较长时间。
- 日志中的未知事件、损坏或读不完整的最后一行会阻止自动停止。工具调用缺少结果时，步骤或回合结束也不会把它算作已完成。等待期间，已知有活动或状态不明的日志突然消失或被清空，也会阻止 `safe` / `wait`，直到日志恢复、超时或你取消。
- dvm 无法看到工具启动的、完全独立于 DSH 日志之外的后台进程。这类后台写入无法纳入 safe / wait 判定。
- DSH 升级改动日志格式时，dvm 可能变得更保守，需要更新版本才能识别新事件。
- dvm 工作时请不要再启动 Desktop。结束旧进程后、替换链接前，dvm 会再检查一次；如果发现新的 Desktop 就放弃切换并报错。
- 只影响 Desktop 固定的 `profiles\desktop`。`dsh --profile web` 等其他独立实例不受影响，也不由 dvm 管理。

## 4. 路径和环境变量

通常不需要配置。需要自定义时，在**同一个终端/环境中**设置变量后再运行 dvm；如果 Desktop 本身也使用自定义 `DSH_HOME`，两边必须一致。

| 变量 | 含义 |
| --- | --- |
| `DSH_HOME` | DSH 数据目录，默认 `%USERPROFILE%\.dsh`。Desktop profile 固定为 `%DSH_HOME%\profiles\desktop`。 |
| `DVM_HOME` | 版本库根目录，默认 `%DSH_HOME%\dvm`，下面是 `versions` 和 `lock`。接管并切换后不要再改；链接不会自动跟着搬。 |
| `DVM_DSH_EXE` | 官方 Desktop 可执行文件的完整路径，用于识别进程。默认会查找 `%LOCALAPPDATA%\Programs\DeepSeek Harness\DeepSeek Harness.exe`，并辅助用 `dsh-desktop-host` 命令行特征识别。新安装位置或便携版识别不到时设置它。 |

例如只在当前 PowerShell 会话中临时设置：

```powershell
$env:DSH_HOME = 'D:\dsh-data'
dvm status
```

`dvm status` 会打印最终采用的路径和识别方式。Windows 用户环境变量可在系统设置中修改，或用 `[Environment]::SetEnvironmentVariable('DVM_DSH_EXE', 'D:\Apps\DeepSeek Harness\DeepSeek Harness.exe', 'User')` 写入用户环境；新开的终端才会读取。

## 5. 常见问题

**dvm 说它在 DSH 进程树内。**

切换会结束整棵 Desktop 进程树，包括当前 dvm。请从系统开始菜单单独打开 Windows Terminal 或 PowerShell 再运行，不要在 DSH 的终端、任务或工具里运行切换命令。

**`init` 说 profile 已经是链接，或不是普通目录。**

说明它已经被 dvm 接管（用 `dvm list` / `dvm current` 查看），或者被其他工具做成了链接。dvm 不会贸然接管来历不明的链接，以免删除错误的目标。

**`init` 说找不到 profile。**

先启动一次 Desktop，让它创建 `profiles\desktop`；或者检查 `DSH_HOME` 是否指到了正确位置。

**Desktop 明明开着，`dvm status` 却没识别到。**

确认程序位置，并设置 `DVM_DSH_EXE`。自定义安装路径、便携版或测试版尤其需要。改完后重新打开终端再运行 `dvm status`。

**检测到多个独立的 Desktop 进程树，或进程身份发生变化。**

dvm 无法确认这些进程树各自使用哪份日志。即使指定 `--on-busy kill`，也会拒绝同时结束多个独立实例。请先保存任务并手动退出多余的 Desktop，再运行 `dvm status` 核对路径和进程。若等待期间 Desktop 重启或进程身份无法确认，请检查状态后重试。

**停止或切换中途失败。**

如果只有部分进程成功终止，dvm 会尝试恢复剩余的挂起进程。请先检查 Desktop 状态，必要时完全退出后重新打开。如果替换链接失败，dvm 会尝试恢复原链接。恢复失败时请保留报错中的备份，先用 `dvm list` 和 `dvm status` 确认入口及版本目录。

**提示 dvm-bridge 握手超时、连接中断或持久化失败。**

握手最多等待 5 秒，较短的 `--timeout` 优先。检查 `dvm status` 的路径、当前版本与插件状态，确认双方使用相同的 `DSH_HOME`，完全退出 Desktop，必要时用 `dvm plugin install <当前版本>` 补装后重新打开。确认磁盘空间和会话写入正常。协作失败会取消切换，不会自动改用 `kill`。也可以先自行保存任务、完全退出 Desktop，再运行 `dvm use <名字>`。

**`safe` / `wait` 一直不满足，或等得比预想久。**

任务可能在等审批、还有排队消息，或遇到了无法确定的日志。看 `dvm status` 输出的状态；用 `--timeout` 限定等待，或按 `Ctrl+C` 取消后用 `--on-busy kill` / `safe` 重试。超时或取消不会动 profile。

**切换完成后 Desktop 看起来还是旧环境。**

用 `dvm current` 和 `dvm list` 检查链接指向。重启提示仅表示已发出启动请求，不能保证界面或插件加载完成。如果启动失败，已成功切换的链接会保留。请检查 `DVM_DSH_EXE` 并手动启动 Desktop。

**`rename` 或 `remove` 拒绝执行。**

目标当前已激活。先用 `dvm use` 切到另一个版本，再重命名或删除它。

### 还原为普通目录（卸载 dvm）

dvm 没有常驻服务，也不写注册表。先完全退出 Desktop，对需要保留的每个已安装插件的版本执行 `dvm plugin remove <名字>`，再移除 dvm。若要不再使用它，先**完全退出 Desktop**，确认要保留的版本目录，再把 `profiles\desktop` 的 junction 移除，并把该版本的真实目录移回原位。**请先检查版本内部是否有指向该版本目录的绝对链接。** 手动移动目录会使这些链接失效。若有此类链接，请先备份并记录其目标，移动后改指新位置，确认插件可用前保留备份。若希望直接保留链接和版本目录，可以只移除 `dvm.exe`。

以下示例假设使用默认路径，要还原的是 `default`，且已确认没有需要调整的内部绝对链接。

```powershell
# 只删除 junction 本身；不要对链接执行 Remove-Item -Recurse
cmd /c rmdir "$env:USERPROFILE\.dsh\profiles\desktop"

# 把真实目录移回固定位置；如果要保留的是 work，就把路径中的 default 改成 work
Move-Item "$env:USERPROFILE\.dsh\dvm\versions\default" `
          "$env:USERPROFILE\.dsh\profiles\desktop"
```

确认 Desktop 恢复正常后，才可以删除不再需要的 `%USERPROFILE%\.dsh\dvm` 和 `dvm.exe`。如果设置过 `DVM_HOME`、`DSH_HOME`，请使用对应的实际路径。不要用递归删除命令直接删除一个 junction。

## 6. 用 Rust 从源码构建

源码在 <https://github.com/276179395/dvm>。从仓库构建时先克隆：

```powershell
git clone https://github.com/276179395/dvm.git
cd dvm
```

### 6.1 工具链

项目使用 Rust 2024 edition，请使用 **Rust 1.95 或更新版本**，并安装 MSVC Build Tools 的 C++ 工具链和 Windows SDK。首次构建需要联网下载 crate 并编译依赖。

### 6.2 构建和运行

在仓库根目录：

```powershell
cargo build --release

# release 产物
.\target\release\dvm.exe --version
.\target\release\dvm.exe --help

# 不构建 release 也可以直接运行
cargo run -- --help
```

release 二进制是 `target\release\dvm.exe`，可以按 1.1 节的两种方式直接运行或放入 `PATH`。也可以让 Cargo 安装到它自己的 bin 目录（通常已经在用户 `PATH` 中）：

```powershell
cargo install --path . --locked
# 已安装过且改了源码时：
cargo install --path . --locked --force
```

之后在新终端里用 `dvm --version` 验证。`cargo install` 不会替你接管 profile，首次使用仍然要运行 `dvm init`。

### 6.3 修改源码后的检查

插件测试和 Windows 假 Host 联测需要 Node.js 24 或更新版本。

```powershell
node plugin/dvm-bridge.test.mjs
cargo fmt --check
cargo clippy --all-targets -- -D warnings
cargo test
cargo build --release
```

单元测试和端到端测试都使用临时 `DSH_HOME`；端到端测试用带标记的假 Desktop 进程，不会接触真实 profile，也不会结束真实 Desktop。源码结构、切换与等待机制的维护约束见 [AGENTS.md](AGENTS.md)。

## 7. 许可证

dvm 以 [MIT 许可证](LICENSE)发布，版权所有 © 2026 dyh64。
