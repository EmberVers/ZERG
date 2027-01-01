# ZERG

ZERG 为 Codex 提供本机日志检索、命令执行和并行派工。Agent 决定任务怎么拆、交给谁、用多少思考强度。内核按给定的依赖和资源安排执行，记录结果并校验交付文件。

## Windows x64 安装

**[下载最新版 ZERG-Setup.exe](https://github.com/EmberVers/ZERG/releases/latest/download/ZERG-Setup.exe)** · [查看版本说明和 SHA-256](https://github.com/EmberVers/ZERG/releases/latest)

下载、安装和托盘更新都无需 GitHub 账号或 GitHub CLI。Windows 安装包尚未签名。

1. 先准备好 Codex。并行派工还需要已登录、可从命令行运行的 Codex CLI。按任务需要安装 Python、PowerShell 7 或 Node.js。
2. 双击安装包并确认。程序安装到当前用户的 `%LOCALAPPDATA%\ZERG`，在 Codex 的 `config.toml` 注册 ZERG MCP，启用本机执行、派工和项目内写入。更新已有配置时会保存备份。若检测到手工配置的同名服务，安装会停止。各机单独管理 Hook、信任和工作约定。
3. 新建一个 Codex 会话，发一句「请调用 `zerg_info`，告诉我 ZERG 的版本」。能返回版本号就说明连接成功。已有会话可能需要在保存工作后重启 Codex 才能刷新连接。

## 更新

右键 Windows 通知区域的 **ZERG** 图标，选择 **检查更新**。从 0.14.10 起，图标是黑白螺旋，旧版为绿色 **Z**。有新版本时托盘会从公开的 GitHub Release 下载、校验并安装新版。托盘只在点击时联网，不会关闭 Codex。等正在执行的任务全部结束后，再重启 Codex 刷新旧连接。

自 **0.14.4** 起，托盘直接从固定的 [GitHub Release 公开清单](https://github.com/EmberVers/ZERG/releases/latest/download/ZERG-Update.json) 读取版本号和安装包的 SHA-256 摘要，再按清单指定的版本标签（tag）下载对应的安装包。整个过程不占用 GitHub API 额度，无需 Git、GitHub CLI（`gh`）或 GitHub 账号。网络限制仍可能影响 GitHub 下载。

如果你装的是 **0.14.0**，请从上方的公开下载入口获取最新版，手动覆盖安装一次。**0.14.1–0.14.3** 用户遇到 GitHub API 限流时，也可以从同一入口下载并覆盖安装一次。

更新中断后，先恢复网络或腾出磁盘空间，再点一次 **检查更新**。从 0.14.2 起，安装器会先写临时文件，校验完整后才放到正式路径。已下载的完整安装包可以复用。若正式路径上已有损坏或被改动的文件，安装器会保留原件并停止。

「登录时启动」默认关闭。退出托盘后可在开始菜单重新打开 ZERG。

## 日常用法

- 小任务直接做。长日志用 `zerg_execute` 在本机筛选，需要重复查阅时用 `zerg_index` 和 `zerg_search`。
- 用 `zerg_search` 查日志原文（最多 512 个 UTF-8 字节）。复制相邻几行时保留空格和换行。跨分块也能查到原文和行号，已有索引无需重建。自 **0.14.6** 起，原文精确匹配无结果时，才尝试在同一行内匹配查询中的中文双字词。若查询全是中文双字词，没有长词可定位，补查时按来源从新到旧最多查 512 个块，可指定来源缩小范围。
- 普通会话用 `zerg_run` 的 `auto` 模式提交独立任务。没有并行空间时交回当前会话。指定 `swarm` 可要求派工。强度默认 `medium`。
- 只有受用户任命的总管才用 `zerg_role` 任职。总管只做决策和最终验收，只对接模块负责人，不亲自写代码、编译、调试或测试。派工指定 `mode=swarm`，选择临时 Fork（`topology=forks`）或侧栏会话（`topology=foremen`）。
- 自 **0.14.9** 起，已启用 ZERG 原生 Hook 的 Codex 会提醒受任总管在处理完必要的协作后，回到用户正在讨论的话题。若用户已暂停讨论、换了话题或结束讨论，以用户最新意图为准。仅安装 MCP 不会启用这条提示。
- Fork 每批 1–4 岗，岗间不能互设依赖。建议省略 `max_parallel`。如需指定，可超过本批岗数，上限为 4。
- 自 **0.14.7** 起，单岗 Fork 省略 `subagents` 或填 `0` 时，公共说明和本岗任务在第一轮一起送达，返工也适用。多岗或带下级时仍先走公共准备轮。宿主的本地会话预览可能包含首条任务正文，请勿在任务里放密钥或票据。
- 全只读调研填 `delivery=research`。实现填 `delivery=implementation`，至少一岗获写入授权。每个写岗须列出独占文件，并实际新建或修改清单内文件。逻辑资源仍按名称全局独占。自 **0.14.6** 起，不同项目的同名文件只要实际路径不同，就可并发写入。旧版进程仍可能按资源名阻塞同名写入，建议等同一项目的旧批次写完再用新版。进程按宿主权限运行。
- 多岗侧栏反复监控时可用[重复正文引用](sidebar-repeat.md)缩短输出，不减少查询。

  自 **0.14.5** 起，Windows 安装器将 `sidebar-repeat.md` 放在本次安装版本的 `ZERG-Tray.exe` 同目录（`%LOCALAPPDATA%\ZERG\versions\<版本-摘要>\`），不改全局工作纪律或技能。

  可在已有的 `functions.exec` 调用中顺带读取该文件，按需复用其中的示例，无需额外调用轮次。首次显示全文，后续仅在能确认正文和签名均未变化且原文仍可见时引用编号。遇到异常或无法确认时显示受影响项的全文，复核和终验时全部显示全文。

### 连续发信的短回执（0.14.8 起，可选）

同一会话频繁向其他会话发送已授权消息时，可将 [sidebar-ack.js](sidebar-ack.js) 中的 `ack` 放入已有的 `functions.exec` 发送脚本，复用一次加载。安装器把脚本放在当前 `ZERG-Tray.exe` 旁。偶尔发信可直接查看原回执。

在原发送调用后用 `text(ack(threadId, result))` 展示返回值，`threadId` 必须来自请求目标，`result` 是该次发送的原始工具响应。函数本身不发信。成功时显示“已发出 #序号”，同一轮内多次发送也各有编号。失败、目标不符或格式异常时返回原响应，沿用原来的错误处理。

需要核对时在同一会话用 `load('zerg:sent:'+n)` 取回第 n 条的 `threadId` 和 `turnId`。引用缺失时回查原会话，切勿自动重发。发送成功不表示对方已处理、已批准或已完成。来信、交付依据与验收步骤保持原样。

### 交付与验收（自 0.14.4 起）

自 **0.14.10** 起，创建批次的会话可以用 `zerg_status(run_id)` 查询 Fork 和侧栏团队，也可以用 `zerg_result(run_id, task)` 读取指定岗位已上报的摘要和证据。查看整个批次时省略 `task`。等待和验收仍用 `zerg_team`。

Fork 某岗的交付文件缺失、为空或路径校验失败时，其他岗的有效简报会保留。整批仍为 `blocked`，不能验收，也不会自动释放写入预留。

1. 并行实现期间各岗只读自查或预览，不做公共构建和测试。自 **0.14.6** 起，交付文字可用普通缩进，工具不会仅凭缩进判定为代码块。
2. 总管用 `zerg_team` 的 `watch` 默认等齐交付（`until=ready`）。侧栏的 `watch` 和 `receipt` 都要用 `bindings` 列全已派任务与会话的对应关系（`task`、`thread_id`）。核对计划 `status=delivered` 并确认各岗及下级全员停笔，Fork 还须确认 `stopped=true`。默认 `watch` 核验成功会附上文件清单 `files` 和交付证明 `proof`，缺 `proof` 再取 `receipt`。
3. 工具只报告事实，`next_action="review"` 提示 Agent 核对交付，不会自动通过。`status`、`watch` 和 `receipt` 保留 `ready_to_build` 作为旧接口的交付标记，不表示要求构建。纯调研直接审核结论和证据，纯文档核对内容，均无需编译。
4. 需合编时，由执行侧一名指定的集成负责人在实现全员停笔后的下一阶段集中构建和公共验证，可由现任模块负责人兼任。必要时另派后续批次，授权独占写入实际验收记录。避免空派、并发构建和重复编译。问题交回原模块修正，停笔后由集成负责人复验，通过再附版本、产物位置和验证证据交验。
5. 总管按用户要求核对每批交付，通过后用 `accept` 提交验收证据 `evidence` 和对应的 `proof`。返工或交付文件变更后，旧证明失效，须重新获取回执并验收。

## 从源码构建

在有 Rust 2024 工具链、MSVC、.NET Framework 4.8 和 PowerShell 7 的 Windows x64 上，从仓库根运行以下命令。

```powershell
cargo test --release --locked
pwsh -NoProfile -File tray/Build.ps1 -Test
```

`tray/Build.ps1` 默认在仓库上一级的 `Local\package` 目录生成安装包 `ZERG-Setup.exe` 和更新清单 `ZERG-Update.json`。可用 `-Output` 指定其他目录。正式发布时，必须将同一次构建生成的这两个文件一起上传到对应版本的 GitHub Release，确保版本和安装包摘要一致。

测试默认离线运行。如需验证真实公开下载，可在输出目录运行 `./TrayTest.exe --online`。该检查只将最新正式版下载到测试目录并校验，不启动安装包。

## 许可

ZERG 采用[自定义 MIT-NC 许可](../LICENSE)。你可以在工作和商业项目中使用 ZERG，也可以对用它开发的独立产品和服务收费。禁止出售 ZERG 本身、收费转售 ZERG 的修改版，或收费托管 ZERG 及其修改版。

### 断线、重复交付与分阶段执行

- Foremen 的任务身份是 `run_id / task / revision`，与承载它的对话分开保存。原模块负责人断线后，用原对话、无票据的 `zerg_team(action=claim)` 重取同一轮 assignment。先核对当前工作区的中间成果，不盲写。其他对话无权接管。完全相同的 report 可重试，不能覆盖已记录交付或绕过 revision 检查。
- 总管的通知是提示，不是状态源。重启和下一次用户输入时从 SQLite 回读未验收的交付；`zerg_team(status/watch)` 仍是权威查询。watch(change) 沿用旧 cursor 可补查错过的变化，返回任务依赖边。所有写者停笔及 receipt 校验仍是验收前提。
- Forks 完成组内会话、停笔、归档核验后，在控制器仍存活时直接事务提交报告。若控制器在启动 app-server **之前**中断，状态明确显示 `next_action=restart`，主管可调用 `zerg_team(action=restart)`（同 run_id、任务 ID、资源预留，新 revision）。若已启动 app-server 但写入与归档无法确认，仍然保留资源、拒绝取消和重复派工。每个角色在发出 turn/start 前落库派工意图，在 RPC 回应后记录 thread_id、turn_id，收到终止事件后记录 observation。即使中途崩溃，已记录的角色/轮次仍可对账；observation=completed 不表示校验过交付、停笔和归档。私有 app-server 中 ephemeral 对话不能被另一进程凭线程 ID 恢复；目前没有可靠的宿主证据可支撑在写到一半时自动续接这种 fork。需要断线后续接原会话的任务请使用可持续存在的 Foremen 会话。
- 分阶段的计划利用现有 `depends_on`，不新增独立状态源。并行模块在同一轮提交后，明确授权的集成负责人才能集中编译，然后测试依赖编译交付。不要让每个并行模块各自编译。编译和测试的实际指令、产物及写权限应由主管明确给出，不由 ZERG 从任务名称猜测。返工通过 revise 重开故障任务及依赖其结果的后续任务，保留不受影响的已交付分支。前提是所有要返工的执行者已停笔。
