# ZERG

ZERG 为 Codex 提供本机日志检索、命令执行和并行派工。Agent 决定任务怎么拆、交给谁、用多少思考强度。内核按给定的依赖和资源安排执行，记录结果并校验交付文件。

## Windows x64 安装

**[下载最新版 ZERG-Setup.exe](https://github.com/EmberVers/ZERG/releases/latest/download/ZERG-Setup.exe)** · [查看版本说明和 SHA-256](https://github.com/EmberVers/ZERG/releases/latest)

下载和安装无需 GitHub 账号或 GitHub CLI。0.14.0 的安装包尚未签名。

1. 先准备好 Codex。并行派工还需要已登录、可从命令行运行的 Codex CLI。按任务需要安装 Python、PowerShell 7 或 Node.js。
2. 双击安装包并确认。程序安装到当前用户的 `%LOCALAPPDATA%\ZERG`，在 Codex 的 `config.toml` 注册 ZERG MCP，启用本机执行、派工和项目内写入。更新已有配置时会保存备份。若检测到手工配置的同名服务，安装会停止。各机单独管理 Hook、信任和工作约定。
3. 新建一个 Codex 会话，发一句「请调用 `zerg_info`，告诉我 ZERG 的版本」。能返回版本号就说明连接成功。已有会话可能需要在保存工作后重启 Codex 才能刷新连接。

## 更新

可以随时从上方链接手动下载新版安装包。也可以右键 Windows 通知区域的绿色 Z，选择「检查更新」。**0.14.0 的托盘更新需要已登录的 [GitHub CLI](https://cli.github.com/)**，请将它安装到 Program Files 并登录 github.com。

托盘仅在点击时查询正式版。发现新版后会下载、核对大小及 GitHub 提供的 SHA-256 并安装。「登录时启动」默认关闭。退出托盘后可在开始菜单重新打开 ZERG。

## 日常用法

- 小任务直接做。长日志用 `zerg_execute` 在本机筛选，需要重复查阅时用 `zerg_index` 和 `zerg_search`。
- 普通会话用 `zerg_run` 的 `auto` 模式提交独立任务。没有并行空间时交回当前会话。显式使用 `swarm` 可要求派工。强度默认 `medium`。写入须先获授权并指定各自独占的文件，资源声明用于协调，进程按宿主权限运行。
- 只有受用户任命的总管才使用 `zerg_role` 任职。总管派工指定 `mode=swarm`、`topology=forks` 或 `foremen`，并填写 `delivery=research` 或 `implementation`。临时 Fork 交付后，确认 `watch` 返回 `stopped` 和 `ready_to_build`，复用随附回执，缺少时再取 `receipt`。核验证据或统一构建通过后方可 `accept`。

## 从源码构建

在有 Rust 2024 工具链、MSVC、.NET Framework 4.8 和 PowerShell 7 的 Windows x64 上，从仓库根运行以下命令。

```powershell
cargo test --release --locked
pwsh -NoProfile -File tray/Build.ps1 -Test
```

默认输出在仓库上一级的 `Local\package\ZERG-Setup.exe`。可用 `-Output` 指定其他目录。此仓库只包含编译和测试所需的内核、托盘与安装程序，没有开发机的运行记录和个人配置。
