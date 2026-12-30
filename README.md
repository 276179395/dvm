# dvm

用 `dvm use work` 切到工作配置，用 `dvm use default` 切回日常配置。每套配置称为一个 **profile**，可以有自己的插件、设置和默认模型。

dvm 是为官方 **DeepSeek Harness Desktop** 开发的第三方工具，提供命令行和图形界面，只管理 Desktop 的 profile，不改动 DSH 程序，也不管理 Web 等其他实例。Windows 发布版支持 **Windows 10/11 x64 + NTFS**，无需管理员权限。源码适配范围见 [工程约束和验证方法](AGENTS.md)。

> **dvm 不隔离 API 密钥。** 不同 profile 可以选不同的模型，但仍可能使用同一把密钥。[了解哪些内容会共享](#哪些内容会共享)

## 第一次使用

1. 从 [GitHub Releases](https://github.com/276179395/dvm/releases/latest) 下载程序，或[从源码构建](#从源码构建)。**v0.1.2** 尚未提供图形界面、`new`、协作插件、自动重启和版本回收。使用这些功能前请确认版本支持。
2. 至少启动一次官方 Desktop。保存工作，完全退出 Desktop。
3. 从开始菜单单独打开 PowerShell。不要在 DSH 内置终端或 Agent 工具中切换，dvm 可能需要关闭整个 Desktop。

下文假设 `dvm.exe` 已加入 `PATH`。如果直接在下载目录打开 PowerShell，把命令里的 `dvm` 换成 `.\dvm.exe` 即可。

先运行只读检查，确认显示的 DSH 数据目录和 Desktop 路径正确。

```powershell
dvm status
```

第一次运行 `dvm init` 会把现有配置移入版本库，命名为 `default`。在 Windows 上也会为兼容的 profile 安装协作插件。Desktop 仍从原路径读取配置。**这一步不会额外保留备份，请提前备份重要配置。**

下面的命令接管原配置，复制一份叫 `work`，然后切到副本。

```powershell
dvm init          # 只需运行一次
dvm create work
dvm use work
dvm list
```

看到 `* work` 后，手动打开 Desktop。现在可以在 `work` 里试新插件，或更改新会话的默认模型。想回到原来的配置，保存工作并退出 Desktop，运行 `dvm use default` 后再打开。

## 图形界面

将同一版本的 `dvmUI` 和 `dvm` 可执行文件放在同一目录，再打开 `dvmUI`。在 Windows 上可从资源管理器双击 `dvmUI.exe`。「版本管理」可以接管现有目录、创建空白版本或副本、切换、重命名和回收版本。「Desktop 诊断」显示路径、进程和工作状态，也可以查看上一次操作的输出。

界面默认选择「等待任务完成」（`wait`），期限为 600 秒。可在表单中调整期限或选择「等待安全点」（`safe`）、「立即结束」（`kill`）。在 Windows 上运行中切换使用等待策略时，当前 profile 需要加载协作插件。要中断操作，点击「请求取消」并等命令返回。已经开始的终止或回收可能继续，以命令输出和刷新后的状态为准。

## 从空白开始，还是复制现有配置？

| 想做什么 | 运行命令 | 得到什么 |
| --- | --- | --- |
| 从空白开始 | `dvm new clean` | 空目录，不复制设置、插件或密钥，也不安装协作插件 |
| 沿用当前配置 | `dvm create test` | 当前 profile 的副本，包括其中的插件、模型偏好和自定义配置 |
| 从指定配置开始 | `dvm create test --from default` | `default` 的副本，`--from` 也接受目录路径 |

两种创建方式都不会自动切换。运行 `dvm use clean` 后，Desktop 首次启动时会初始化这套配置。

`new` 不会关闭 Desktop。`create` 从当前使用的 profile 或其子目录复制时会先关闭 Desktop，复制其他版本时可以保持运行。复制会保留目录链接，包括 `node_modules` 内的链接。入口指向缺失版本或其子目录时，`new`、`create` 和 `rename` 会拒绝补齐该版本路径。先用 `dvm use` 选择一个已有版本。

## 哪些内容会共享

**dvm 只切换 profile 目录。** 我们把全局凭据留给 DSH 管理，避免切换 Desktop 配置时覆盖 Web 或其他实例正在用的密钥。代价是无法用 dvm 隔离账号、用量或账单。

| 内容 | 切换 profile 后 |
| --- | --- |
| profile 内的插件、模型提供商、API 地址、新会话默认模型 | 跟随所选 profile。已有会话可以继续使用自己记录的模型 |
| DSH 全局凭据、环境变量 | 仍然可用。即使是 `new` 创建的空白 profile，也可能直接使用已有密钥 |
| 会话记录、profile 外部链接指向的目录 | 留在原处，不随 profile 复制或回滚 |

假设 `default` 和 `work` 都使用 `DEEPSEEK_API_KEY`。你在 `work` 中更新这条全局凭据后，切回 `default` 也会用到新值。

**分享副本前请检查配置文件。** 如果密钥直接写在 profile 文件里，`create` 会连同文件一起复制。

使用 Magpie 等第三方工具时，自动同步可能再次写入当前 profile，甚至给新初始化的 profile 添加模型。需要保持空白时，请先检查这些工具的同步设置。

更多说明见 [DSH 凭据管理](https://github.com/deepseek-ai/deepseek-harness/blob/master/packages/credentials/credentials-local/README.md)和 [Magpie 的新 profile 同步逻辑](https://github.com/yetone/magpie/blob/main/internal/agent/dsh.go#L4218-L4260)。

## Desktop 还在运行时怎么切换

最稳妥的办法是保存工作、完全退出 Desktop，再运行 `dvm use work`。如果想让 dvm 等任务完成再切换，可以用下面的命令，最多等 10 分钟。

```powershell
dvm use work --on-busy wait --timeout 600
```

**在 Windows 上运行中切换时，`wait` 和 `safe` 都需要当前正在使用的 profile 已加载 `dvm-bridge`。** 连接失败会取消切换。没有插件时，手动退出 Desktop 就能切换。

| 选项 | 何时关闭 Desktop |
| --- | --- |
| `wait` | 等工具、后台作业、排队消息、审批、上下文压缩和已开始的命令等处理完，所有回合和步骤也结束。等待期间的新任务也算在内 |
| `safe` | 等工具、作业、消息、审批、压缩和已开始的命令等处理完，允许在回合中途结束。尚未保存的进度可能丢失 |
| `kill` | 立即强制结束，可能中断工具调用和文件写入 |

不指定 `--on-busy` 时，如果日志显示空闲，dvm 会直接关闭 Desktop。有任务或状态不明时，会提示你选择。直接回车可取消，非交互环境需要明确指定策略。`init`、`adopt` 和 `create` 需要关闭 Desktop 时也支持这三种选项，无需插件。

- **等待时按 `Ctrl+C` 取消。** `--timeout` 只限制 `safe` 和 `wait` 的等待时间。等待超时或取消时不会切换。请勿强行关闭 dvm，Desktop 可能停在暂停状态。
- **只有 `use` 会尝试重开这次由它关闭的 Desktop。** 加 `--no-restart` 可保持关闭。原本没运行、无法确认程序路径，或由 `init`、`create` 关闭时，请手动打开。
- **三种方式最终都会强制结束 Desktop。** `safe` 和 `wait` 也不能保证保存全部进度。DSH 升级、日志不完整可能导致等待无法结束，日志之外独立运行的后台程序也可能无法被发现。切换期间请勿自行启动 Desktop。
- **状态不明时会继续等待。** 冻结后会从头复核日志。未知事件、损坏或不完整的尾行、重复注册未结束的后台作业，以及原有活动日志消失或只剩会话头、空白或空帧，都会阻止等待通过。
- **脱离进程树的进程仍然存活时会中止。** 如果旧主进程已经退出或进程树发生变化，dvm 会核实先前识别到的进程是否退出。看到残留 PID 时，请等它们退出后再试。

### 什么时候要装协作插件

只在退出 Desktop 后切换，可以不装。`init` 会给兼容的 profile 自动安装，`create` 会复制已有插件。`new` 创建的 profile 需要先切过去并启动一次 Desktop，再完全退出后补装。

```powershell
dvm plugin install clean
```

下次打开 `clean` 时插件生效。移除时先完全退出 Desktop，再运行 `dvm plugin remove clean`。插件随 dvm 提供，无需另装 Node.js。

插件按官方 Windows Desktop `0.3.0-rc.5` 核对。其他版本或第三方打包版可能无法识别进程、加载插件或自动重启。

## 常用命令

| 命令 | 作用 |
| --- | --- |
| `dvm list` | 列出所有 profile，`*` 表示当前使用的配置。加 `--json` 输出供程序读取的版本列表和入口状态 |
| `dvm current` | 查看当前名称 |
| `dvm status` | 只读检查路径、插件文件和 Desktop 进程。仅在检测到单棵进程树时判定任务状态 |
| `dvm use work` | 切换到 `work`，已经在用时不做任何改动 |
| `dvm rename work coding` | 把 `work` 改名为 `coding` 并更新内部绝对链接，操作前先切到其他 profile |
| `dvm remove work` | 把 `work` 移入 Windows 回收站，操作前先切到其他 profile。交互时需要确认，非交互时须加 `--yes` 或 `-y` |

名字用英文字母或数字开头，可包含 `-`、`_` 和 `.`，最长 80 个字符。不能以点结尾，不能用 `CON`、`NUL` 等 Windows 保留名。活动标记和新名字冲突检查均忽略 ASCII 大小写。

运行 `dvm --help` 查看全部命令和别名，用 `dvm use --help` 查看切换选项。

## 从回收站还原版本

`remove` 和 `rename` 会保护入口指向的版本，包括入口指向版本子目录的情况。开始回收前可以按 Ctrl+C 取消，开始后请等系统返回。系统不支持回收或操作失败时会报错，请检查原目录和回收站。

按名称、原位置和删除时间在 Windows 回收站找到对应目录，确认版本库的 `versions` 下没有同名条目，再右键选择「还原」。用 `dvm list` 核对后，按需使用 `dvm use work` 激活。

## 常见问题

<details>
<summary>找不到 profile，或提示已经接管</summary>

先启动一次 Desktop，再退出并检查 `dvm status` 中的数据目录。如果 `profiles\desktop` 已是目录链接，用 `dvm list` 和 `dvm current` 查看当前配置。不要反复运行 `init` 或删除来历不明的链接。

</details>

<details>
<summary>Desktop 开着却没被识别，或提示有多个实例</summary>

先保存工作并手动退出多余实例。dvm 无法确认进程身份时，即使选择 `kill` 也会拒绝结束进程。安装位置特殊时，在 PowerShell 中指定实际程序路径后重新检查。

```powershell
$env:DVM_DSH_EXE = 'D:\Apps\DeepSeek Harness\DeepSeek Harness.exe'
dvm status
```

| 环境变量 | 用途 |
| --- | --- |
| `DVM_DSH_EXE` | Desktop 主程序的完整路径 |
| `DSH_HOME` | DSH 数据目录，默认 `%USERPROFILE%\.dsh`。dvm 和 Desktop 必须使用同一位置 |
| `DVM_HOME` | 版本库目录，默认 `%DSH_HOME%\dvm`。请选择 desktop profile 外的位置。接管后更改它不会自动迁移已有配置 |

</details>

<details>
<summary>等待一直不结束，或提示插件连接失败</summary>

按 `Ctrl+C` 取消等待，用 `dvm status` 查看是否有待审批任务、排队消息或无法判断的会话。插件文件存在只说明已经安装。请确认当前 profile 安装插件后已重新启动 Desktop，并检查磁盘空间和会话能否正常保存。

如果 `init` 提示已接管但安装失败，退出 Desktop 后直接运行 `dvm plugin install default`。遇到配置冲突时先备份并检查 `cordis.patch.yml` 和 `dvm-bridge.mjs`。急需切换时可保存工作、手动退出 Desktop，再运行 `dvm use <名字>`。

</details>

<details>
<summary>切换中途失败，或切换后 Desktop 没有打开</summary>

先用 `dvm current` 和 `dvm status` 确认结果。Desktop 可能已经关闭，但配置仍是原来的。若提示恢复失败，请保留报错中列出的备份，确认目录位置前不要删除文件。

如果提示已切换但启动失败，新配置仍然生效。确认旧 Desktop 完全退出后手动打开即可。

</details>

<details>
<summary>如何卸载 dvm 并恢复普通目录</summary>

如果只想停止使用命令，完全退出 Desktop，移除已安装的协作插件，再删除 `dvmUI.exe` 和 `dvm.exe` 即可。保留版本库和目录链接，Desktop 仍可使用当前配置。

要把配置移回原位置，请按以下步骤操作。

1. 完全退出 Desktop，用 `dvm list` 和 `dvm status` 核对要保留的目录并备份。对每个已安装插件的版本运行 `dvm plugin remove <名字>`。
2. 检查版本内是否有指向自身目录的绝对链接。移动后这些链接需要改到新位置，请提前记录目标。
3. 以下 PowerShell 示例仅适用于默认路径，保留的版本为 `default`。自定义路径请按实际位置替换。**只移除目录链接，切勿递归删除 `profiles\desktop`。**

```powershell
$entry = "$env:USERPROFILE\.dsh\profiles\desktop"
$source = "$env:USERPROFILE\.dsh\dvm\versions\default"
if ((Get-Item -LiteralPath $entry -ErrorAction Stop).LinkType -ne 'Junction') {
    throw '入口不是目录连接，请检查路径'
}
if (-not (Test-Path -LiteralPath $source -PathType Container)) {
    throw '找不到要还原的配置，请检查路径'
}
cmd /c rmdir "$entry"
if ($LASTEXITCODE -ne 0) { throw '未能移除目录连接，请停止操作' }
Move-Item -LiteralPath $source -Destination $entry -ErrorAction Stop
```

4. 修正需要调整的绝对链接，重新打开 Desktop 验证配置和插件。确认其他版本也不再需要后，再清理版本库和这两个可执行文件。

</details>

## 从源码构建

命令帮助以本机的 `dvm --help` 和 `dvm use --help` 为准。其他构建和验证环境见 [AGENTS.md](AGENTS.md)。

在 Windows 上安装 Rust 1.95+、MSVC Build Tools 的 C++ 工具链和 Windows SDK，然后运行以下命令。

```powershell
git clone https://github.com/276179395/dvm.git
cd dvm
cargo build --release --locked --features gui
.\target\release\dvm.exe --help
.\target\release\dvmUI.exe
```

两个程序都在 `target\release`。只构建命令行时运行 `cargo build --release --locked --bin dvm`。可以用 `cargo install --path . --locked --features gui` 安装两个程序，或用 `cargo install --path . --locked --bin dvm` 只安装命令行。

开发约定和测试方法见 [AGENTS.md](AGENTS.md)。

[MIT 许可证](LICENSE) © 2026 dyh64
