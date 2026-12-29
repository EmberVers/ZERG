# ZERG

ZERG 为 Codex 提供本机日志检索、命令执行和并行派工。Agent 决定任务怎么拆、交给谁、用多少思考强度。内核按给定的依赖和资源安排执行，记录结果并校验交付文件。

## Windows x64 安装与更新

1. 在目标电脑上准备好 Codex。并行派工还需要已登录、可从命令行运行的 Codex CLI。按任务需要安装 Python、PowerShell 7 或 Node.js。
2. 登录有仓库读取权限的 GitHub 账号，下载[最新版 ZERG-Setup.exe](https://github.com/EmberVers/ZERG/releases/latest/download/ZERG-Setup.exe)，双击确认。程序装在当前用户的 `%LOCALAPPDATA%\ZERG`，并向 Codex 的 `config.toml` 写入 ZERG MCP 配置，允许本机执行、派工及项目内写入。旧配置有备份。遇到手工配置的同名服务会停止。各机单独管理 Hook、信任和工作约定。
3. 在新建的 Codex 会话中要求调用 `zerg_info` 确认版本。已有连接可能继续使用旧内核，保存工作后重启 Codex 即可刷新。
4. 在 Windows 通知区域找到薄荷绿色的 Z。右键选「检查更新」会查询最新正式版，若有新版将下载、核对大小及 GitHub 提供的 SHA-256 并安装。请先把 [GitHub CLI](https://cli.github.com/) 安装到 Program Files 并用有权限的账号登录 github.com。程序不定时轮询，不内置令牌。可勾选「登录时启动」，默认关闭。退出托盘后可在开始菜单重新打开 ZERG。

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
