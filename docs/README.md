# ZERG

ZERG 为 Codex 提供本机日志检索、命令执行和并行派工。Agent 决定任务怎么拆、交给谁、用多少思考强度。内核按给定的依赖和资源安排执行，记录结果并校验交付文件。

## Windows x64 安装

**[下载最新版 ZERG-Setup.exe](https://github.com/EmberVers/ZERG/releases/latest/download/ZERG-Setup.exe)** · [查看版本说明和 SHA-256](https://github.com/EmberVers/ZERG/releases/latest)

下载、安装和托盘更新都无需 GitHub 账号或 GitHub CLI。Windows 安装包尚未签名。

1. 先准备好 Codex。并行派工还需要已登录、可从命令行运行的 Codex CLI。按任务需要安装 Python、PowerShell 7 或 Node.js。
2. 双击安装包并确认。程序安装到当前用户的 `%LOCALAPPDATA%\ZERG`，在 Codex 的 `config.toml` 注册 ZERG MCP，启用本机执行、派工和项目内写入。更新已有配置时会保存备份。若检测到手工配置的同名服务，安装会停止。各机单独管理 Hook、信任和工作约定。
3. 新建一个 Codex 会话，发一句「请调用 `zerg_info`，告诉我 ZERG 的版本」。能返回版本号就说明连接成功。已有会话可能需要在保存工作后重启 Codex 才能刷新连接。

## 更新

右键 Windows 通知区域的绿色 **Z**，选择 **检查更新**。有新版本时托盘会从公开的 GitHub Release 下载、校验并安装新版。托盘只在点击时联网，不会关闭 Codex。旧连接可以等工作结束后重启 Codex 再刷新。

如果你装的是 **0.14.0**，请先从上方链接手动覆盖安装一次。自 0.14.1 起，托盘可以直接访问公开版本。网络受限时仍可手动下载安装。

更新中断后，先恢复网络或腾出磁盘空间，再点一次 **检查更新**。从 0.14.2 起，安装器会先写临时文件，校验完整后才放到正式路径。已下载的完整安装包可以复用。若正式路径上已有损坏或被改动的文件，安装器会保留原件并停止。

「登录时启动」默认关闭。退出托盘后可在开始菜单重新打开 ZERG。

## 日常用法

- 小任务直接做。长日志用 `zerg_execute` 在本机筛选，需要重复查阅时用 `zerg_index` 和 `zerg_search`。
- 从同一份日志复制相邻几行，用 `zerg_search` 查原文（最多 512 个 UTF-8 字节）。保留行间的空格和换行格式。跨分块也可以查到原文和行号，已有索引无需重建。
- 普通会话用 `zerg_run` 的 `auto` 模式提交独立任务。没有并行空间时交回当前会话。显式使用 `swarm` 可要求派工。强度默认 `medium`。写入须先获授权并指定各自独占的文件，资源声明用于协调，进程按宿主权限运行。
- 只有受用户任命的总管才使用 `zerg_role` 任职。总管派工指定 `mode=swarm`，选择临时 Fork（`topology=forks`）或侧栏会话（`topology=foremen`），并填写 `delivery=research` 或 `implementation`。
- 总管用 `zerg_team` 的 `watch` 默认等齐交付（`until=ready`）。侧栏的 `watch` 和 `receipt` 都要用 `bindings` 列全已派任务与会话的对应关系（`task`、`thread_id`）。两种方式都要确认 `ready_to_build=true`，Fork 还须确认 `stopped=true`。核验通过时，默认的 `watch` 会附上文件清单 `files` 和交付证明 `proof`。若缺少 `proof`，显式调用 `receipt` 获取。
- 确认全员停笔后，总管核对调研证据，或对实现统一构建并验收。通过后用 `accept` 提交验收证据 `evidence` 和本次 `proof`。返工或交付文件变更后，旧证明失效，须重新获取回执并验收。

## 从源码构建

在有 Rust 2024 工具链、MSVC、.NET Framework 4.8 和 PowerShell 7 的 Windows x64 上，从仓库根运行以下命令。

```powershell
cargo test --release --locked
pwsh -NoProfile -File tray/Build.ps1 -Test
```

默认输出在仓库上一级的 `Local\package\ZERG-Setup.exe`。可用 `-Output` 指定其他目录。测试默认离线运行。如需验证真实公开下载，可在输出目录运行 `./TrayTest.exe --online`。该检查只将最新正式版下载到测试目录并校验，不启动安装包。
