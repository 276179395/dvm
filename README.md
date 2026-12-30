# 使用教程

`dvm` 用来给官方 DeepSeek Harness Desktop 切换 **profile**。一个 profile 保存一套 Desktop 插件、设置和 patch。dvm 把真实的 profile 目录收进自己的版本库，再让固定路径 `$DSH_HOME/profiles/desktop` 指向版本库中的某一个版本；切换版本时，只更换这个目录链接。

它的用法类似 nvm / pyenv：安装多个版本，选一个作为当前版本。区别是 dvm 管理的是 Desktop profile 目录，不负责安装或升级 DSH 本体。dvm 不是 DSH 官方组件，不修改 DSH 程序。

> 目前仅支持 **Windows 10/11 x64**，使用 NTFS junction，不需要管理员权限或开发者模式。

## 1. 安装和运行

### 1.1 准备

- 已安装并至少启动过一次官方 DSH Desktop，这样 profile 目录已经存在。
- 从 [GitHub Releases](https://github.com/276179395/dvm/releases/latest) 下载程序，或按[第 6 节](#6-用-rust-从源码构建)自行构建。使用图形界面时，请将 `dvmUI.exe` 和 `dvm.exe` 放在同一目录。仅使用命令行时只需 `dvm.exe`。

#### 图形界面

从资源管理器双击 `dvmUI.exe`。在「版本管理」中查看当前 profile、接管现有目录、创建副本，或切换、重命名、回收版本。「Desktop 诊断」显示路径、进程和工作状态，也可查看上一次操作的命令输出。

需要处理正在运行的 Desktop 时，界面默认选择「等待任务完成」（`wait`），最长等待 600 秒。可在表单中调整期限，或明确选择「等待安全点」（`safe`）或「立即结束」（`kill`）。如需中断，点击「请求取消」并等待命令返回。写操作返回后就可以关闭窗口。已经开始的终止或回收可能继续，请以命令输出和刷新后的状态为准。如果本次操作结束了 Desktop，请手动打开它。

#### 命令行

请使用**独立于 DSH Desktop 的终端**，例如 Windows Terminal、PowerShell 或 cmd。dvm 会拒绝从 Desktop 进程树内执行需要停止 Desktop 的命令。

以下示例假设 `dvm` 已经可以直接调用。如果还没有加入 `PATH`，请使用 `dvm.exe` 的实际路径。例如从 Release 下载后放到 `C:\path\to\dvm`，就在该目录中运行：

```powershell
cd C:\path\to\dvm
.\dvm.exe --version
.\dvm.exe status
```

如果希望以后直接输入 `dvm`，可以把 `dvm.exe` 放到 `%USERPROFILE%\bin` 并把这个目录加入用户环境变量。下面使用 Release 下载的 `dvm.exe` 或从源码构建的 `target\release\dvm.exe` 的实际路径。这段只需执行一次，然后打开新终端：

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

`init` 会先在入口旁准备临时链接。同卷接管时移动原目录，跨卷时先复制并保留原目录，等新入口验证成功后再清理原目录。接管后如果需要独立副本，请使用 `dvm create`。

### 1.3 创建一个可切换的变体：`create`

```powershell
# 从 default 复制出一个独立版本 work；新版本不会自动激活
dvm create work --from default

# 把 desktop 链接切到 work
dvm use work
```

如果当时还开着 Desktop，`create`（来源是当前活动版本时）和 `use` 会按下一节的规则先结束它；切换本身**不会自动启动** Desktop，完成后请手动重新打开。

`work` 有自己的 profile 目录。用 `dvm create` 克隆时，`node_modules` 中的目录链接会保留，指向源目录内部的链接会改指副本中的对应位置。接管和重命名时，dvm 也会更新指向原目录内部的绝对链接。外部目录链接仍指向原目标，两个版本可能共享这些目录。

确认新版本可用后再切回去：

```powershell
dvm use default
# 重新打开 Desktop
```

### 1.4 日常命令

| 命令 | 作用 |
| --- | --- |
| `dvm init [名字]` / `dvm adopt <名字>` | 接管尚未受管的真实 `desktop` 目录；名字默认 `default`。已经是链接或不存在时报错。 |
| `dvm use <名字>` / `dvm switch <名字>` | 把 `desktop` 链接切到已有版本。版本不存在等错误会在结束 Desktop **之前**检查；已激活时是无操作。只切链接，不启动 Desktop。 |
| `dvm create <名字> [--from <来源>]` / `dvm clone ...` | 从当前 profile 或指定来源复制一个新版本；来源可以是版本名，也可以是路径。新版本不会自动激活。 |
| `dvm list` / `dvm ls` | 列出所有版本，`*` 标出当前版本；未接管的真实目录、悬空或未知链接也会显示。加 `--json` 输出供程序读取的版本列表和入口状态。 |
| `dvm current` / `dvm cur` | 输出当前版本名。 |
| `dvm status` / `dvm st` | 只读检查路径和进程。只有检测到单棵 Desktop 进程树时才判定工作状态。 |
| `dvm rename <旧名> <新名>` | 重命名未激活的版本，并更新版本内部的绝对链接。 |
| `dvm remove <名字>` / `dvm rm <名字>` | 把非活动版本目录移入 Windows 回收站。交互时需要确认，非交互时须加 `--yes` 或 `-y`。 |

所有命令都可以加 `--help` 查看内置帮助，例如 `dvm use --help`。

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

- `init` 建立入口链接，`use` 更换链接，`create` 只复制新版本，不改变当前入口。
- `rename`、`remove` 会保护入口指向的版本，包括入口指向其子目录的情况。若入口指向尚不存在的版本或其子目录，`create` 和 `rename` 会拒绝补齐该路径，以免意外激活版本。先用 `dvm use` 选一个已有版本。
- 切换后已经在内存中的旧 Desktop 进程不会热更新；所有模式最后都会结束它，请等 dvm 完成后再重新打开 Desktop。

### 从回收站还原版本

`dvm remove work` 会把整个 `work` 目录移入 Windows 回收站。`--yes` 只跳过确认。开始回收前可以按 Ctrl+C 取消，开始后请等系统返回。若系统不支持回收或操作失败，dvm 会报错，不会改用永久删除。请检查原目录和回收站。

要找回版本，请在回收站按名称、原位置和删除时间找到对应目录，确认 `versions` 下没有同名条目，再右键选择“还原”。运行 `dvm list` 核对后，按需用 `dvm use work` 激活。不要覆盖同名目录。回收站被清空或系统清理后，无法通过这种方式找回版本。

## 3. Desktop 正在运行怎么办

当操作需要改动当前正被 Desktop 使用的 profile 时——`use`、`init`/`adopt`，以及从活动 profile 内取源的 `create`——dvm 会先检查 Desktop 和任务状态：

- **Desktop 没在运行**：直接操作。
- **在运行，日志确认空闲且状态明确**：不提问，直接结束整个 Desktop 进程树再操作。
- **自动判定空闲后、真正结束前状态变了**：如果出现新活动或日志变得不确定，又没有显式 `--on-busy`，dvm 会恢复进程并报错，profile 保持不变。
- **有活动任务，或状态无法确定**：交互终端会显示三个选择；非交互环境必须用 `--on-busy` 明确指定，否则报错，不结束进程也不改 profile。

三个选择的区别：

| 选择 | 等什么 | 代价 |
| --- | --- | --- |
| `kill` | 不等，立刻结束整个 Desktop 进程树 | 正在生成的回答、工具调用、后台作业和排队消息都会丢失。 |
| `safe` | 等到安全点：没有在途工具调用、运行中的后台作业、排队消息，并且日志状态能确定 | 可能在一次工具调用完成后、模型还在继续生成时结束。它**不是**事务性 checkpoint：回合可能没有结束，之后的内存中进度会丢；已经落盘的文件和工具结果仍在。 |
| `wait` | 等到当前所有回合、步骤、工具调用、后台作业和排队消息都完成，且日志状态能确定 | 最不容易打断任务，但可能要等很久；期间又发新消息会延长等待。 |

三种选择都用于停止 Desktop。停止后，dvm 继续执行你请求的命令，`create` 不切换链接。**操作完成后请手动重新打开 Desktop。**

交互提示接受 `1`/`2`/`3` 或 `kill`/`safe`/`wait`。输入无效或直接回车会取消操作。非交互使用时：

```powershell
dvm use work --on-busy kill

dvm use work --on-busy safe --poll-ms 100
dvm use work --on-busy wait --timeout 1800

# init、adopt、create 也接受同一组选项
dvm init default --on-busy wait --timeout 600
```

- `--timeout <秒>` 只对 `safe`/`wait` 生效。等待到期后，dvm 不会开始终止进程或改动 profile。如果已经挂起进程，会先尝试恢复。终止请求发出后的退出确认不计入等待超时。
- `--poll-ms <毫秒>` 调整状态轮询间隔，默认 50，允许 20–5000。
- 等待时终端会打印状态。要取消请按 `Ctrl+C`；不要直接关闭终端或强杀 dvm 进程。取消后 profile 不变。

### 这些判定有多可靠

dvm 是外挂工具，只能重放 DSH 写入 `$DSH_HOME/sessions` 的日志，没有 DSH 提供的暂停或 checkpoint 接口，所以 safe / wait 都是**保守的启发式判定**：

- 自动停止、`safe` 和 `wait` 在挂起 Desktop 后会从头复核日志，以免漏掉文件大小和修改时间都没变的改写。日志很多时，Desktop 可能会暂停较长时间。
- 日志中的未知事件、损坏、读不完整的最后一行，或当前后台作业未结束就重复注册同一 ID，都会阻止自动停止和两种等待策略。工具调用缺少结果时，步骤或回合结束也不会把它算作已完成。
- 等待期间，已知有活动或状态不明的日志突然消失、被清空，或重写后只剩会话头、空白，也会阻止放行，直到日志恢复、超时或你取消。
- 如果主进程退出后仍有已识别的子进程存活，或已识别的进程脱离进程树后仍在运行，dvm 会中止操作，列出残留 PID，保留原 profile。请确认这些进程已退出后再重试。
- dvm 无法看到工具启动的、完全独立于 DSH 日志之外的后台进程。这类后台写入无法纳入 safe / wait 判定。
- DSH 升级改动日志格式时，dvm 可能变得更保守，需要更新版本才能识别新事件。
- dvm 工作时请不要再启动 Desktop。结束旧进程后、替换链接前，dvm 会再检查一次；如果发现新的 Desktop 就放弃切换并报错。
- 只影响 Desktop 固定的 `profiles\desktop`。`dsh --profile web` 等其他独立实例不受影响，也不由 dvm 管理。

## 4. 路径和环境变量

通常不需要配置。需要自定义时，在**同一个终端/环境中**设置变量后再运行 dvm；如果 Desktop 本身也使用自定义 `DSH_HOME`，两边必须一致。

| 变量 | 含义 |
| --- | --- |
| `DSH_HOME` | DSH 数据目录，默认 `%USERPROFILE%\.dsh`。Desktop profile 固定为 `%DSH_HOME%\profiles\desktop`。 |
| `DVM_HOME` | 版本库根目录，默认 `%DSH_HOME%\dvm`，下面是 `versions` 和 `lock`。不能把版本库放进 desktop profile。接管并切换后不要再改，链接不会自动跟着搬。 |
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

**`safe` / `wait` 一直不满足，或等得比预想久。**

任务可能在等审批、还有排队消息，或遇到了无法确定的日志。看 `dvm status` 输出的状态；用 `--timeout` 限定等待，或按 `Ctrl+C` 取消后用 `--on-busy kill` / `safe` 重试。超时或取消不会动 profile。

**切换完成后 Desktop 看起来还是旧环境。**

切换时 Desktop 必须先完全退出，dvm 不会替你重新打开。请重新启动 Desktop；如果它仍在运行，说明切换没有成功或你打开的是另一个实例。用 `dvm current` 和 `dvm list` 检查链接指向。

**`rename` 或 `remove` 拒绝执行。**

先用 `dvm list` 核对入口和版本。如果入口指向该版本或其子目录，请先用 `dvm use` 切到另一个版本。若提示无法回收，请检查目录占用情况及所在驱动器的回收站设置。

### 还原为普通目录（卸载 dvm）

dvm 没有常驻服务，也不写注册表。若要不再使用它，先**完全退出 Desktop**，确认要保留的版本目录，再把 `profiles\desktop` 的 junction 移除，并把该版本的真实目录移回原位。**请先检查版本内部是否有指向该版本目录的绝对链接。** 手动移动目录会使这些链接失效。若有此类链接，请先备份并记录其目标，移动后改指新位置，确认插件可用前保留备份。若希望直接保留链接和版本目录，可以只移除 `dvmUI.exe` 和 `dvm.exe`。

以下示例假设使用默认路径，要还原的是 `default`，且已确认没有需要调整的内部绝对链接。

```powershell
# 只删除 junction 本身；不要对链接执行 Remove-Item -Recurse
cmd /c rmdir "$env:USERPROFILE\.dsh\profiles\desktop"

# 把真实目录移回固定位置；如果要保留的是 work，就把路径中的 default 改成 work
Move-Item "$env:USERPROFILE\.dsh\dvm\versions\default" `
          "$env:USERPROFILE\.dsh\profiles\desktop"
```

确认 Desktop 恢复正常后，才可以删除不再需要的 `%USERPROFILE%\.dsh\dvm` 和这两个可执行文件。如果设置过 `DVM_HOME`、`DSH_HOME`，请使用对应的实际路径。不要用递归删除命令直接删除一个 junction。

## 6. 用 Rust 从源码构建

源码在 <https://github.com/276179395/dvm>。从仓库构建时先克隆：

```powershell
git clone https://github.com/276179395/dvm.git
cd dvm
```

### 6.1 工具链

项目使用 Rust 2024 edition，请使用 **Rust 1.95 或更新版本**，并安装 MSVC Build Tools 的 C++ 工具链和 Windows SDK。首次构建需要联网下载 crate 并编译依赖。

### 6.2 构建和运行

在仓库根目录构建图形界面和命令行：

```powershell
cargo build --locked --release --features gui
.\target\release\dvm.exe --version
.\target\release\dvmUI.exe
```

只构建或安装命令行时，可以省略 `gui` 功能：

```powershell
cargo build --locked --release --bin dvm
cargo run -- --help
cargo install --path . --locked --bin dvm
```

使用 `cargo install --path . --locked --features gui` 可将两个程序一起安装到 Cargo 的 bin 目录。安装完成后可从资源管理器打开 `dvmUI.exe`，或在独立终端运行 `dvm --help`。

### 6.3 修改源码后的检查

```powershell
cargo fmt --check
cargo clippy --locked --features gui --all-targets -- -D warnings
cargo test --locked --features gui
cargo build --locked --release --features gui
```

单元测试和端到端测试都使用临时 `DSH_HOME`；端到端测试用带标记的假 Desktop 进程，不会接触真实 profile，也不会结束真实 Desktop。源码结构、切换与等待机制的维护约束见 [AGENTS.md](AGENTS.md)。

## 7. 许可证

dvm 以 [MIT 许可证](LICENSE)发布，版权所有 © 2026 dyh64。
