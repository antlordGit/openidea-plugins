# antlord-agents 性能与内存优化计划

**决策建议**　保留 Rust/WASM、Web Tab 和 xterm.js。先减少空闲时的外部进程调用与输出时的重复绘制，再根据分进程测量结果决定是否投入 Rust 代理。当前优先处理代理断开与关闭，并在验证前同步 WASM 产物。

**基线**　2026-12-19，工作区 [antlord-agents 0.1.9](../plugin.toml#L3)，[SDK v0.1.60](../Cargo.toml)，插件 API ^1.23。本文是设计稿，所有数字均为源码中的常量或标明的建议值，尚无实测收益。代码块用于说明局部改法，新增的字段和辅助函数需要在实施时接入。链接行号对应本次工作区，后续以函数名定位。

## 0.1.9 优化后复核

**更新于 2026-12-19。** 本节记录第一轮实现后的静态审查。下面的“已落地”指工作区源码中已有相应逻辑，运行效果和发布产物另行确认。后文第 0–8 节保留设计依据，涉及下一轮优先级时以本节为准。

| 状态 | 对照原计划 | 下一步 |
| --- | --- | --- |
| 源码已落地 | §1–3 已移除面板 700 ms 轮询、按模板复用 SID 查询、合并绘制、跳过隐藏页装饰、去重 PTY 尺寸 | 保留现有架构，修正下列调度与资源回收问题 |
| 源码已落地 | §5–6 已提供三档回滚行数、比较代理脚本内容、分开写入两份日志 | 先确认实际加载的 WASM 与源码同步 |
| 部分落地 | §1、§2、§4、§6、§7 的调度退避、会话快照、局部刷新、日志合并和队列观测 | 按下列清单逐项处理 |
| 暂缓 | §7 更改额度返还时机、§8 原生 Rust 代理 | 取得持续排队或代理独占内存数据后再决定 |

### P0 · 代理断开与关闭

- [ ] **处理客户端正常断开后的空读。** [服务端监听循环](../web/pty-broker.py#L137)把客户端加入读集合，[接收分支](../web/pty-broker.py#L192)只在异常时清理连接。对端正常关闭时，`recv()` 会返回空字节，下一轮仍可能立即就绪。长时间没有新客户端或新输出时，代理可能持续空转。建议在处理帧头之前统一处理断开，清除旧连接的半帧，保留服务端 PTY 和重放缓冲。

```python
# 替换 server() 中接收客户端数据的部分，后续沿用原有帧解析。
try:
    chunk = client.recv(65536)
except OSError:
    chunk = b""
if not chunk:
    received.clear()
    client.close()
    client = None
    continue
received.extend(chunk)
```

**验收**　断开后旧 socket 从读集合移除，空闲时不持续唤醒。新客户端接管后仍能看到重放内容，CLI 进程标识保持不变。

- [ ] **修正快速关闭被当作重连的判断。** [broker_seen](../src/lib.rs#L1427) 在启动、就绪或探活时更新记录。[flush_broker_quits](../src/lib.rs#L1444) 先取走全部待清理项，遇到 `seen + 1500 >= closed_ms` 便跳过。例如收到 pong 后 800 ms 关页，即使之后没有页面接管，2 秒后仍会跳过清理，且没有下一次检查。这个问题与空读叠加时，残留代理还可能占用 CPU。

**处理方案**　保留 2 秒宽限。以页面实例区分旧页和新页，启动握手携带实例标识，待清理记录保存会话 key、最近已知实例和关闭时刻。宿主关闭事件只有 key 时，不能推断具体关闭的是哪一页。宽限期内向当前同 key 页面发送带唯一请求标识的探活，只有仍持有该会话的活动页面对此次请求的有效回应才能取消清理。对启动中或投递失败的情况安排有界复核，避免误杀。保持显式删除直接停止代理。单独改成 `seen > closed_ms` 仍无法覆盖新页先接管、旧页后关闭的乱序事件。

**验收**　快速关页且无人接管时，宽限和复核结束后代理及其 CLI 退出。拖动、换窗、新页先就绪三种情况下都保留原 CLI。清理失败有记录，不静默丢弃。

### P0 · 验证和发布前同步产物

- [ ] **重建 [dist/plugin.wasm](../dist/plugin.wasm)。** 本次静态检查仍能在产物中找到旧的 `syncPausedUntil`，未找到新源码中的 `terminal:scrollback` 和 `panel.log`。[面板 HTML](../src/lib.rs#L147) 和 [Python 脚本](../src/lib.rs#L76) 经 `include_str!` 编译进 WASM。只替换 web 目录无法更新这两部分。

在仓库根目录使用 `openidea-plugin build antlord-agents`，重新加载对应产物后再采集基线。后续修改上述内嵌资源或 Rust 代码时再次构建。此处是待执行步骤，本次文档维护未运行构建。

**验收**　确认 IDE 加载的是本次构建的文件，设置保存后新开终端采用所选回滚行数，面板空闲时没有旧的 700 ms 同步消息。字符串检查仅用于发现版本差异。

### P1 · 调度和内存

- [ ] **普通聚焦不重置退避。** [focus_session](../src/lib.rs#L1333) 在只有 `used_changed` 时也传入 `reset = true`，[schedule_watch_for](../src/lib.rs#L639) 会取消整个项目的定时器并丢失档位。只更新最近使用时间时保留存储和最近会话排序，跳过标题重排程。SID 变化可用现有快照重新计算工作，不推迟其他会话已有的更早期限。

```rust
// 在改写 running 和 op 之前判断，保留原来的保存与状态处理。
let lifecycle_changed = !session.running || session.op != op || fresh_start;
if lifecycle_changed || sid_changed {
    let root = project_root(ctx);
    let timer_id = watch_timer_id(root.as_deref());
    self.schedule_watch_for(&timer_id, &sessions, lifecycle_changed);
}
```

- [ ] **同一轮只计算一次下一次唤醒。** [handle_watch_timer](../src/lib.rs#L678) 已经计算下一轮，[handle_events 末尾](../src/lib.rs#L453) 又通过 `schedule_watch` 读取整个列表。仅收到 watch 事件时跳过末尾重复读取。混合事件批次若后续又改变会话状态，仍要以最后状态重算。**验收**　连续切换会话不会把 15 秒档重置到初始档，纯 watch 事件不额外读取一次会话列表。
- [ ] **减少深拷贝。** [panel_data_from](../src/lib.rs#L2015) 将 `sessions.to_vec()` 换为引用列表排序。[sync_sessions](../src/lib.rs#L2878) 只记录实际变更的下标和旧 SID、标题，保存失败时逆序恢复。保存成功后再推送。**验收**　无变化时不复制全部字符串和图标，失败时不会把未持久化的结果推给页面。

```rust
let mut sorted: Vec<&Session> = sessions.iter().collect();
sorted.sort_by(|a, b| b.created_ms.cmp(&a.created_ms).then_with(|| b.id.cmp(&a.id)));
// 下方构造 JSON 时遍历 sorted，保留原快照的顺序。
```

- [ ] **限制改名缓存寿命。** [插入记录](../src/lib.rs#L1377) 后目前主要靠[标题回读](../src/lib.rs#L2944)清除。无标题命令或长期读不到文件的会话可能一直留在表内。插入前和已有同步事件中执行 `self.recent_renames.retain(|_, (_, until)| *until > now);`，删除、批量关闭和清空时移除相应 key。**验收**　过期记录随下一次维护清除，删除后缓存中不再保留对应标题。
- [ ] **缩小 Codex 候选范围并校验归属。** [命令模板](../src/lib.rs#L131) 枚举整个历史目录，[pick_unclaimed](../src/lib.rs#L2785) 仅用时间、格式和本项目已占用集合筛选。优先筛选可能的日期和时间范围，再依据可核实的会话元数据匹配项目。覆盖跨日和路径差异。归属不明或多个候选无法区分时保留未绑定状态，沿用恢复确认流程。**验收**　两个项目同时开会话不会互相绑定，无法确认时不自动恢复其他会话。

### P1 · 日志与界面

- [ ] **让诊断开关和批量写入真正生效。** [diagnostic_log_enabled](../src/lib.rs#L219) 读取 `terminal:diagnostic-log`，现有设置页没有对应的写入入口。增加默认关闭、可保存和回填的选项，明确生效时机。Python 的 `ANTLORD_AGENTS_DEBUG` 单独控制。[消息末尾](../src/lib.rs#L992) 和[事件末尾](../src/lib.rs#L454) 不再无条件刷盘。保留 32 条或 8 KiB 阈值、严重错误即时记录，剩余内容在关闭和已有低频维护事件刷出。**验收**　关闭诊断时无常规详细日志，开启时零散消息能合并写入并读到队列峰值。
- [ ] **只更新状态有变化的行。** [applyData](../web/panel.html#L776) 结构一致时把新旧快照传给 [patchVisibleRows](../web/panel.html#L547)。同一索引对应相同 ID 时才使用下面的跳过条件。结构变化继续全量渲染。**验收**　单条状态变化只改一行，重复快照不重写状态节点，行内改名和多选保持原样。

```js
// 在已确认 sameStructure(previousState, state) 的循环里使用。
const old = previousState.sessions[i];
if (old.running === session.running && old.taskDone === session.taskDone &&
    old.needsAction === session.needsAction) continue;
```

- [ ] **拖动后使旧排序缓存失效。** [dragover](../web/terminal.html#L1684) 已移动 DOM，但 [renderQuick](../web/terminal.html#L1729) 仍按旧数组去重。在已有 `dragend` 的 `persistQuickOrder()` 前设置 `quickRendered = false`。[宿主保存分支](../src/lib.rs#L919) 失败时先将当前已保存顺序回传给发起页，再上报错误。**验收**　保存失败能恢复原顺序，成功后各标签顺序一致，普通聚焦仍能跳过重复绘制。
- [ ] **区分自然退出与强制关闭。** [finish](../web/terminal.html#L566) 立即设置 `ended`，[异步写入回调](../web/terminal.html#L1076) 可能跳过最后一批通知。自然退出先停止输入、延时回车和光标闪烁，允许当前批次解析排空后再发一次退出，设置有界超时。排空计数与可选诊断计数分开，显式关闭直接作废旧批次。**验收**　末尾完成提示不漏报、不重复，退出后仍可滚动和复制。
- [ ] **排除本地 Python 缓存。** 后续在[仓库忽略规则](../../.gitignore)中加入 `__pycache__/`，打包时排除字节码缓存。**验收**　提交和发布内容中无本地缓存文件。

---

## 第一轮设计与验收依据

以下第 0–8 节记录优化前的现象与原设计。源码链接已按本次复核定位到对应实现，已完成的改动无需重复实施。

### 第一轮决策表

| 优先级 | 改动 | 主要观察量 | 必须保留 |
| --- | --- | --- | --- |
| P0 · 1 | 统一标题同步调度 | 每分钟自动同步次数、空闲 CPU | 双向改名、手动刷新、跨项目隔离 |
| P0 · 2 | 合并会话 ID 探测和存储读取 | 每轮 Shell 调用数、面板打开耗时 | 恢复原会话、避免重复绑定 |
| P0 · 3 | 合并终端绘制与尺寸计算 | 每帧装饰次数、长输出时的交互延迟 | 后台输出、通知、首键与输入法 |
| P1 · 4 | 减少侧边栏重建和重复配置消息 | 列表重建、消息大小、存储读取次数 | 搜索、折叠、多选、行内编辑 |
| P1 · 5 | 提供回滚行数选项，区分退出与销毁 | 不同容量下的内存增量、关闭后残留 | 回看、历史跳转、拖动重连 |
| P1 · 6 | 减少代理脚本和日志 I/O | 写入次数、字节数、失败诊断可用性 | 可恢复启动、必要错误信息 |
| P2 · 7 | 分析输出排队，按需收紧流控 | 待解析峰值、重连耗时、退出尾部输出 | ACK 顺序、通知去重、无丢字 |
| P2 · 8 | 评估 Python 代理的替代方案 | 代理进程独占内存、进程数、发布成本 | 同一会话只启动一个智能体 |

P0 优先处理能直接从调用链确认的重复工作。P1 允许用户选择内存与回看深度的取舍。P2 只有在前两批完成后仍有可归因的问题时实施。[antlord-commit 的生成流程](../../antlord-commit/src/lib.rs#L105)由命令触发，使用宿主读取差异、发起请求并写回，不走这条常驻终端链路，本轮保持原样。选择器和最近会话弹窗也保持原样。

### 先确定成本来自哪里

一条运行中的会话占用的资源分布在多个位置。Web Tab 是宿主里的页面，不能按每个标签一个独立浏览器进程估算。

```text
侧栏 panel.html ──消息──▶ Rust/WASM ──宿主调用──▶ 存储、Shell、标签管理
                              │
                         配置与状态事件
                              ▼
Web Tab / xterm.js ◀──▶ 宿主 PTY ◀──▶ Python client ◀──▶ Python server ◀──▶ 智能体 CLI
                                      └── 仅启用代理时走这条路径 ──┘
```

依据为[官方架构](https://openidea.sh/zh/contribute/architecture/overview)、[插件沙箱](https://openidea.sh/zh/plugins/architecture)、[视图与终端](https://openidea.sh/zh/plugins/guides/views)和[宿主的 xterm 创建代码](https://github.com/l0ng-ai/openidea/blob/v0.1.60/src/features/terminal/xterm.ts)。将业务逻辑移到 WASM 不会自动释放终端缓冲区。Windows 由 [brokerUsable](../web/terminal.html#L474) 排除在 Python 路径外，测量结果应分平台记录。

## 0. 建立可比较的基线

由开发者在本机验证。固定 IDE 版本、项目、窗口尺寸、CLI、输出量和时间窗口。先记录仅打开项目，再记录打开空面板、1 个和 4 个运行会话、输出稳定后、关闭所有标签后。需要观察上限时再增加到 8 个。[v0.1.60 的网页 PTY 桥](https://github.com/l0ng-ai/openidea/blob/v0.1.60/src/features/plugins/views/ptyBridge.ts#L4)按插件计数，当前上限为 8 个，不能用 10 个同时活动的网页 PTY 作为基线。

| 观察面 | 记录方法 | 判断依据 |
| --- | --- | --- |
| 空闲开销 | 稳定后取同样的 60 秒，记录 IDE、Web 内容、代理和 CLI 各自 CPU，用计数器记录同步和进程调用 | 先比调用次数，再看 CPU。CLI 自身活动单列 |
| 常驻内存 | 分组记录同一口径的内存。优先使用可用的独占内存指标，只有 RSS 时注明共享页误差 | 每组分别计算 (4 会话值 − 1 会话值) / 3。继续观察关闭后进程和页面数量是否恢复 |
| 大量输出 | 记录同一段输出下的可见帧数、装饰次数、待解析字节峰值、输入到显示的延迟分布 | 对照前后台、短输出与滚动缓冲已满时的差异 |
| 关闭与回连 | 分别记录拖动标签、关闭标签、删除会话后的代理数量和 CLI 进程标识 | 拖动后原 CLI 仍在，真正关闭后不遗留无人使用的代理 |

只在诊断模式累计数字，每个观察窗口输出一次汇总。避免按字符写日志，避免采集终端正文、路径、命令参数和密钥。多次取相同时间窗口的中位数。关闭后内存没有立刻回落时，先核查存活进程、页面、监听器和队列，再判断是否存在泄漏。

## 1. 用一个调度入口管理标题同步

**定位**　[面板消息入口](../web/panel.html#L734) · [面板发送入口](../web/panel.html#L292) · [事件分发](../src/lib.rs#L382) · [schedule_watch_for](../src/lib.rs#L631) · [sync 消息](../src/lib.rs#L1585) · [终端改名](../web/terminal.html#L1359)

优化前，面板每 700 ms 请求一次同步，连续运行时约 86 次/分钟。Rust 的 400 ms 限流挡不住正常间隔。每次同步又可能重新安排 4 秒的 `watch`。宿主[按插件替换同名定时器](https://github.com/l0ng-ai/openidea/blob/v0.1.60/crates/ide-host/src/plugins/api/mod.rs#L4112)，因此频繁操作可能把到期时间反复推后。不能把两种频率相加估算成本。原 `reconcile_sessions` 固定返回 false，实际存活状态主要由页面事件和聚焦探活维护。

### 改法

1. 面板移除周期性 `setInterval`、`syncPausedUntil` 及相关暂停分支，保留 `post` 的发送与异常处理。旧页面的 `sync` 仅请求确保调度已存在，不能每次都执行 Shell。
2. `render` 先从会话快照生成 HTML，去掉首屏同步执行的 `sync_titles`。恢复已有运行记录时安排首次检查。新建、恢复、重新附着、退出、删除和清空都重新计算是否需要调度。两个事件入口 `handle_events` 与 `Views::handle` 共用同一逻辑。
3. 终端识别到 `/rename` 后继续走 [rename_by_key](../src/lib.rs#L1349)，面板操作继续走 `rename_session(..., true)`。前者不回写终端。保留即时显示，为刚改名的 key 短暂跳过旧文件回读，读到同名或宽限期结束后恢复核对。不要暂停整个项目。
4. 原[刷新按钮](../src/lib.rs#L817)只推送已有数据。当前已改为主动核对一次并推送最新快照，连续点击合并。探活、聚焦和代理清理仍分别使用原定时器。

| 项目内的状态 | 建议调度 |
| --- | --- |
| 无项目或无可同步的会话 | 取消本项目的标题定时器 |
| 可识别的运行会话缺少 SID | 首次约 1 秒，未命中按 2、4、8、15 秒退避。新会话立即重置自己的等待 |
| SID 已绑定，存在可读取的标题文件 | 初始沿用 4 秒。连续无变化后逐步放宽到 15 秒，手动刷新可提前 |
| 全部已绑定且没有标题读取命令 | 停止周期检查。保留事件驱动改名和生命周期处理 |

```rust
// 在同一份项目会话快照上判断工作量。两类任务可以同时存在。
fn sync_work(sessions: &[Session]) -> (bool, bool) {
    let (mut need_id, mut need_title) = (false, false);
    for s in sessions.iter().filter(|s| s.running) {
        let Some(p) = profile_for(&s.command) else { continue };
        need_id |= s.sid.is_empty();
        need_title |= !s.sid.is_empty() && p.title_command.is_some();
    }
    (need_id, need_title)
}
```

调度器按 [bucket_key](../src/lib.rs#L2165) 区分项目，建议用 `watch:<项目桶>` 作定时器 ID。分别记录 SID 和标题的到期时刻，取最早一项唤醒，到期时只执行该做的工作。下面是安排单个定时器的局部逻辑。

```rust
// scheduled 保存本插件实例已成功安排的绝对到期时间，单位毫秒。
fn arm_watch(
    scheduled: &mut std::collections::HashMap<String, u64>,
    id: &str, due: u64, now: u64,
) -> Result<(), Error> {
    if scheduled.get(id).is_some_and(|&old| old > now && old <= due) {
        return Ok(());
    }
    let delay = due.saturating_sub(now).clamp(250, 86_400_000) as u32;
    host::schedule(id, delay)?;
    scheduled.insert(id.to_owned(), now.saturating_add(u64::from(delay)));
    Ok(())
}
```

收到定时事件先移除已触发记录，核对当前项目桶，再读取最新会话并安排下一轮。无工作时同时取消宿主定时器和本地记录。窗口关闭或插件重载可能丢失一侧状态，重新打开时应能重建调度。宿主[每插件最多 16 个挂起定时器](https://github.com/l0ng-ai/openidea/blob/v0.1.60/wit/events.wit#L115)，为已有聚焦、探活和清理留余量。调度失败时保留手动刷新、记录一次错误并在下次生命周期事件重试，不能恢复高频轮询。

**验收**　空面板自动同步为零。稳定的 4 秒周期约为 15 次/分钟，15 秒周期约为 4 次/分钟，均不含手动刷新。连续收到无关消息也能按期执行。两个项目互不取消定时器。若文件改名反馈偏慢，先把最长间隔回调到 4 秒。

## 2. 相同的会话文件只查一次

**定位**　[内置命令模板](../src/lib.rs#L114) · [匹配规则](../src/lib.rs#L2785) · [批量读取标题](../src/lib.rs#L2827) · [sync_sessions](../src/lib.rs#L2865) · [存储读写](../src/lib.rs#L2664)

第一轮开始前，标题已按模板合并读取，保留这部分。重复开销发生在绑定 SID 的循环里，每个缺少 SID 的会话都可能调用 `resolve_sid`。例如同一项目 4 个未绑定的 Codex 会话可以重复枚举同一个历史目录。

**改法**　在一次同步内按项目与 `id_command` 复用命令结果。以下代码放在取得单个项目的 `root`、`sessions`、`claimed` 和 `changed` 后，替换原逐会话查询循环。

```rust
let mut scans = std::collections::HashMap::new();
for s in sessions.iter_mut().filter(|s| s.running && s.sid.is_empty()) {
    let Some(p) = profile_for(&s.command) else { continue };
    let output = scans.entry(p.id_command)
        .or_insert_with(|| run_agent_command(p.id_command, &root, ""));
    let Some(raw) = output.as_deref() else { continue };
    if let Some(sid) = pick_unclaimed(raw, &claimed, s.created_ms) {
        claimed.push(sid.clone());
        s.sid = sid;
        changed = true;
    }
}
```

- 缓存只活一轮。失败结果同轮复用，下一轮可重试。不要缓存最终选中的 SID。保持原遍历顺序、创建时间容差、已占用集合与 ID 校验。Codex 的扫描目录跨项目，批处理不能证明候选归属，遇到归属不明确的记录不得放宽匹配或自动猜测。
- [手动聚焦](../src/lib.rs#L1271)和[重建页面](../src/lib.rs#L1094)需要立即决定恢复参数，继续允许按需查询。恢复失败时保持原有用户确认流程。
- 将 `sync_titles` 分离为对当前快照的修改和保存。分别记录 `sid_changed`、`title_changed`。SID 变化要保存，但 [panel_data_from](../src/lib.rs#L2014) 不展示 SID，可跳过全量推送。标题变化先保存成功，再更新标签和面板。读取失败时不能将空列表当作已确认结果覆盖存储。
- 本轮保存、面板投影和判断下次调度复用同一份快照。发生其他写入或跨事件时重新读取，避免旧快照覆盖最新的任务状态。

**验收**　同一轮相同模板最多调用一次 `run_agent_command`。若首选 Shell 未获授权，内部仍可能尝试多个程序，需分开计数。没有数据变化时不保存、不推送。若出现恢复错位，可独立恢复逐会话查询，保留第 1 项。

## 3. 把终端的视觉更新合并到一帧

**定位**　[尺寸读取与启动](../web/terminal.html#L452) · [fitAndResize](../web/terminal.html#L1154) · [光标和消息样式](../web/terminal.html#L1845) · [标签可见性](../web/terminal.html#L2120) · [xterm 事件注册](../web/terminal.html#L2211)

`onScroll` 和 `onRender` 都会扫描当前屏幕的行和 span，清理并重设类名。扫描范围是可见行，和 5000 行历史容量分开计算。光标更新还会读取两个矩形并设置内联样式。一次输出会触发多个入口，先合并这些入口，随后再考虑局部扫描。

### 3.1 可见时合并刷新，隐藏时只记录待更新内容

以下片段放在现有 `tabVisible` 声明之后、`boot()` 调用之前。替换原回调里的绘制语句，避免同时保留两套回调。

```js
const ROWS = 1, SCROLL = 2, CARET = 4, ALL = ROWS | SCROLL | CARET;
let dirty = 0, frame = null;
const canPaint = () => tabVisible !== false && !document.hidden;

function requestPaint(flags) {
  dirty |= flags;
  if (!canPaint() || frame !== null || !dirty) return;
  frame = requestAnimationFrame(() => {
    frame = null;
    if (!canPaint() || !state.terminal) return;
    const work = dirty;
    dirty = 0;
    if (work & ROWS) decorateUserMessages();
    if (work & SCROLL) updateScrollBottom();
    if (work & CARET) updateInputCaret();
  });
}

function syncPaintVisibility() {
  if (!canPaint()) {
    if (frame !== null) cancelAnimationFrame(frame);
    frame = null;
    dirty |= ALL;
    return;
  }
  requestPaint(ALL);
}
```

| 入口 | 新行为 |
| --- | --- |
| `onRender`、`onScroll`、终端尺寸变化 | `requestPaint(ALL)`，一帧只执行一遍装饰 |
| `onWriteParsed`、视口滚动 | `requestPaint(SCROLL \| CARET)`，避免重复扫描 |
| 光标移动、输入框焦点变化 | `requestPaint(CARET)`，失焦直接隐藏自绘光标 |
| `tab.onChange`、`visibilitychange`、初始化读取 tab 后 | 更新可见状态并调用 `syncPaintVisibility()`。重新显示时先校准尺寸，再补画全屏 |
| `focusTerminal`、`scheduleScrollBottomCheck` | 保留聚焦与延时复查语义，把其中的视觉更新交给相同的队列 |

不要用焦点代替可见性，分屏中未聚焦的终端仍需要显示新输出。不能对整个 `handleHostMessage` 加隐藏判断。后台继续执行 `terminal.write`、ANSI 解析、提交识别、完成与待确认通知、探活、ACK 和代理额度返还。终端正常退出后仍允许查看和滚动最后的输出。

### 3.2 避免重复布局和无变化的 PTY 消息

优化前，`dimensions()` 内部已调用 `fit()`，`fitAndResize()` 又先调用一次，代理启动命令还分别取列数和行数。拆成“读取已计算的尺寸”和“确实需要时适配”两步。启动时只计算一次，将同一组尺寸同时传给 `brokerLine` 和 `spawn`。新 PTY 必须重置上一个 PTY 的尺寸缓存。

```js
// 在可见且容器宽高非零的 resize 帧中调用。dimensions() 已执行一次 fit。
let sentSize = null;
function resizeVisiblePty() {
  if (!canPaint() || !state.terminal || state.ended || !state.ptyStarted) return;
  const host = document.getElementById("terminal");
  if (!host || !host.clientWidth || !host.clientHeight) return;
  const { cols, rows } = dimensions();
  const key = [state.sid, cols, rows].join("/");
  if (key === sentSize) return;
  post({ op: "pty-resize", sessionId: state.sid, cols, rows });
  sentSize = key;
  requestPaint(ALL);
}
```

启动时把 `pty-spawn` 实际携带的尺寸写入 `sentSize`，避免首段输出后重复发送。仅由窗口尺寸变化、标签恢复和首次 PTY 就绪安排适配。等待首段输出时若发生尺寸变化，记录待适配标记，首段到达后补发。xterm 的 `onResize` 只触发绘制，避免 `fit → onResize → fit`。启动仍携带初始尺寸，不能让隐藏页或尚未产出数据的进程等待绘制才能启动。

### 3.3 有证据再限制扫描行数

先保留现有 `decorateUserMessages` 作为全屏回退。若采样仍显示该函数占用明显，合并同一帧的渲染行区间，向上、向下各扩一行以修正多行气泡的首尾。相邻行的判定需读取区间外邻居，不能把区间边缘当成消息边缘。滚动、字体变化、窗口重排、缺失行区间或节点被替换时重新扫描可见行。对复用的 span 清除旧标记，只有目标状态改变时才写类名。光标几何读取集中在写入样式前，尺寸或字体变化时使缓存失效。

**验收**　可见时每帧最多一次消息装饰，隐藏时自定义装饰次数为零。无尺寸变化不发重复 resize。后台仍能通知，切回后气泡、滚动按钮和光标正确。若出现样式错位，先退回每帧一次全屏扫描。

## 4. 避免重复重建侧边栏和快捷指令

**定位**　[面板数据推送](../src/lib.rs#L2045) · [会话行](../web/panel.html#L361) · [整表重绘](../web/panel.html#L667) · [数据接收](../web/panel.html#L776) · [快捷指令更新](../web/terminal.html#L1724)

### 4.1 优先更新状态字段

保留现有 `data` 整体消息，先在面板内做局部更新，降低改动范围。按 `session.id` 保存已挂载的行节点，每次全量渲染清空索引。复用 `row()` 里的状态优先级和提示文案。只有运行状态、待确认、已完成变化时，原地更新状态文字、行颜色和鼠标提示。

```js
function presentation(s) {
  if (!s.running) return ["stopped", "已停止"];
  if (s.needsAction) return ["attention", "需要你确认"];
  if (s.taskDone) return ["done", "已完成"];
  return ["running", "运行中"];
}

function patchStatus(node, s) {
  const label = node.querySelector(".meta .state");
  if (!label) return false;
  const [kind, text] = presentation(s);
  node.classList.toggle("running", !!s.running);
  node.classList.toggle("attention", kind === "attention");
  label.className = "state " + kind;
  label.textContent = text;
  node.title = text + " · 创建于 " + fullTime(s.createdAt)
    + (s.running ? "\n点击定位到终端" : "\n点击恢复会话并重新打开终端");
  return true;
}
```

在替换 `state` 前比较新旧快照的项目、数量、顺序、ID、标题、图标、智能体名、短号和创建时间。上述字段变动、筛选条件变化或可见行丢失时走原有全量分支。折叠、过滤掉的条目只更新模型。保持新增选中、删除清理、滚动位置和分组状态。编辑中的标题遇到结构变更时暂存最后一份快照，提交或取消编辑后再协调，已删除条目不能被旧回执恢复。

如诊断发现 PNG 图标导致全量消息较大，再增设仅包含 `id/running/taskDone/needsAction` 的状态消息。全量快照携带项目标识和版本，增量消息缺基线或版本不连续时重新请求全量，不能跨项目套用。

### 4.2 快捷指令仅在内容变化时重建

[初始化参数](../src/lib.rs#L1923)已有指令，页面启动、重新聚焦及保存广播还会再次收到配置。保留这些获取路径以兼容跨窗口重建，改为渲染前比较。比较应反映当前实际顺序，拖动后同步更新本地模型，避免把宿主拒绝的排序当作成功。

```js
const sameCommands = (a, b) => a.length === b.length && a.every((item, i) =>
  item.id === b[i].id && item.name === b[i].name && item.content === b[i].content
);
// 在 renderQuick 内，先按原规则过滤得到 next，再比较。
// 首次必须渲染，包括空列表。浮层位置变更单独处理。
if (quickRendered && sameCommands(quickCommands, next)) return;
```

增加初值为 false 的 `quickRendered`，首次设置好显隐后置为 true。不要在比较通过后清空节点或重测宽度。保留 [noteSessionUsed](../web/terminal.html#L1178) 已有的 1 秒限制。配置保存时复用本次通过校验的 agents 和一次加载的 sessions，避免 [配置广播](../src/lib.rs#L1695)。关键词和快捷指令分别比较，变更时才广播，页面启动仍取最新值。

**验收**　一条任务状态变化不重建整表，未改配置时切换焦点不重建胶囊。若局部更新与模型不一致，退回现有 `render()` 和全量指令渲染。

## 5. 让历史容量可调，按生命周期释放资源

**定位**　[keepAlive](../plugin.toml#L49) · [终端创建](../web/terminal.html#L2190) · [命令历史](../web/terminal.html#L1352) · [历史定位](../web/terminal.html#L1435) · [关闭路径](../src/lib.rs#L1409)

### 5.1 回滚行数与命令历史分开配置

`scrollback: 5000` 是每个终端的回滚上限，实际占用与列宽、输出量及内容相关。建议先保留原默认值，提供 1000、2000、5000 三档，2000 作为低内存候选。只影响新建或重新挂载的页面。500 条命令记录和代理的 1 MiB 重放上限保持独立，避免同时调整后难以判断收益。

1. 在 [settings.html](../web/settings.html#L221) 增加“终端回滚行数”，注明“下次打开终端页面时生效”。[保存](../web/settings.html#L704)与[配置回填](../web/settings.html#L727)使用 `scrollback` 字段。
2. 在 [dialog_message](../src/lib.rs#L1597) 中先校验所有字段再写入。新增插件级存储键 `terminal:scrollback`，旧页面缺字段时保留原配置。[post_dialog_state](../src/lib.rs#L2111) 回传有效值，读取失败或值非法时用 5000。
3. [TerminalTabParams](../src/lib.rs#L237) 新增带默认值的字段，构建参数时赋值。旧标签恢复可能携带旧参数，在 [terminal-launch](../src/lib.rs#L1123) 再附上当前值。此时 xterm 已创建，在启动 PTY 前覆盖选项，避免等待异步参数阻塞页面挂载。

```rust
const DEFAULT_SCROLLBACK: u32 = 5_000;
fn parse_scrollback(value: &Value) -> Option<u32> {
    match value.as_u64()? {
        n @ (1_000 | 2_000 | 5_000) => Some(n as u32),
        _ => None,
    }
}
// 对话框传数字，缺字段沿用旧值，非法值通过 post_dialog_error 回报。
// TerminalTabParams 中使用 #[serde(default = "default_scrollback")]。
fn default_scrollback() -> u32 { DEFAULT_SCROLLBACK }
```

```html
<label for="scrollback">终端回滚行数（下次打开终端页面时生效）</label>
<select id="scrollback">
  <option value="1000">1000 行</option>
  <option value="2000">2000 行</option>
  <option value="5000" selected>5000 行（默认）</option>
</select>
```

```js
// settings.html 顶层。选择框放在不会被 render() 清空的位置。
const scrollbackEl = document.getElementById("scrollback");
function fillScrollback(message) { // 在原 state 分支调用
  scrollbackEl.value = String([1000, 2000, 5000].includes(message.scrollback)
    ? message.scrollback : 5000);
}
function submitSettings() { // 在原保存事件通过校验后调用，替换原 post
  post({ op: "save", agents, quick, scrollback: Number(scrollbackEl.value) });
}
```

```js
// 接入 terminal-launch 的首次启动分支，在 startLaunch() 之前执行。
const validRows = n => [1000, 2000, 5000].includes(n);
const rows = validRows(message.scrollback) ? message.scrollback : state.params.scrollback;
state.terminal.options.scrollback = validRows(rows) ? rows : 5000;
```

[旧行号定位](../web/terminal.html#L1460)原先直接信任 `entry.line`，缓冲裁剪后可能跳错。先确认行号仍有效且命令首个非空行能匹配，失效时复用 `findHistoryLine`。相同命令多次出现时优先使用仍有效的原位置，无法确定时标明按文本近似定位。找不到则保留原提示，不能把过期行号强行夹到屏幕底部。

### 5.2 明确何时可以释放

| 信号 | 保留 | 释放或停止 |
| --- | --- | --- |
| 标签隐藏、失焦 | PTY、解析、通知、历史、代理连接 | 待绘制的帧和纯视觉操作 |
| CLI 自然退出，页面仍打开 | 最后输出、复制、滚动和历史查看 | 输入、重试、延时发送回车、光标闪烁 |
| 拖动、换窗、临时 pagehide | 会话 key、代理及重连能力 | 仅在页面确实销毁时撤销本页监听与帧，不能据此发 session-exit |
| 显式删除 | 现有确认和清除存储语义 | 取消待清理记录，终止代理，发 shutdown，关闭 Web Tab |
| 宿主 tab-closed | [现有 2 秒重连宽限](../src/lib.rs#L1437)与重新附着判断 | 宽限到期确认未重连才清理对应代理 |

沿用 `keepAlive = true`。[宿主隐藏时卸载实现](https://github.com/l0ng-ai/openidea/blob/v0.1.60/src/features/plugins/views/webTabEditor.tsx#L197)与[页面 PTY 关闭实现](https://github.com/l0ng-ai/openidea/blob/v0.1.60/src/features/plugins/views/ptyBridge.ts#L277)表明，直接关闭保活会改变终端生命周期。建议将可取消的帧、延时器和订阅统一登记，仅在永久销毁时幂等取消。不要在 [finish](../web/terminal.html#L566) 内立即销毁 xterm。

**验收**　低容量档在足量输出后能减少页面内存增量，历史和重连行为保持可用。空终端没有明显变化属于合理结果。若定位退化，先恢复 5000 行并保留用户历史。

## 6. 减少代理启动与诊断的磁盘写入

### 6.1 脚本只在缺失或内容变化时写入

[broker_script_file](../src/lib.rs#L1746) 原先每次调用都覆盖写入脚本。[打开标签](../src/lib.rs#L1932)、[页面启动握手](../src/lib.rs#L1128)和[终止代理](../src/lib.rs#L1896)都会调用它。一次打开就可能重复写两次，重新聚焦也可能走到这里。

先采用内容比较，继续使用现有插件私有目录和内嵌脚本，不增加授权。下列片段替换该函数里得到 path 之后的无条件写入。

```rust
if !matches!(host::fs::read_file(&path), Ok(body) if body == BROKER_SCRIPT) {
    host::fs::write_file(&path, BROKER_SCRIPT).ok()?;
}
Some(path)
```

这一步将重复写改为读，文件系统较慢时要同时看读写总耗时。若读取仍有明显成本，只在同一次打开或批量删除操作内复用准备好的路径。跨调用不永久缓存成功标记，避免脚本被移除或插件升级后使用旧文件。写入失败不能继续执行内容不匹配的脚本，启动失败需明确提示，清理失败保留可诊断信息。

### 6.2 区分高频诊断与故障日志

[JS reportLog](../web/terminal.html#L540) 和 [Rust 通知处理](../src/lib.rs#L907) 原先与 Python 的 [log](../web/pty-broker.py#L74) 共用日志文件。当前 [Rust 日志写入函数](../src/lib.rs#L1787) 已改写独立文件，仍需按复核清单减少提前刷盘。

- 默认仅记录失败类别、阶段、时间与重试次数。正常通知开始、收到、跳过等改为内存计数。诊断开关在 JS 发送前和 Rust 写入前生效，避免仅在磁盘层丢弃。
- Rust 使用单独的 `panel.log`，Python 保留 `broker.log`。两份日志设独立上限并注明总预算。Python [启动日志](../web/pty-broker.py#L129) 去掉完整 args，Rust 去掉通知正文。不可将进程输出或用户输入作为诊断内容。
- 详细模式建议累计 32 条或 8 KiB 后合并写一次，超过预算丢弃较早的普通诊断并保留丢弃计数。严重错误即时写入。低频剩余信息在已有生命周期事件中尽力刷出，不为日志新增永久定时器。

```python
# 只保留事件、进程标识和参数数量，避免记录命令内容。
log("server start pid=%d argc=%d" % (pid, len(args)))
```

**验收**　脚本内容不变时重复启动或聚焦无脚本写入。正常任务通知不产生逐条整文件重写。启动失败仍可判定故障阶段。若合并日志不利排障，先恢复错误即时记录，保留脱敏和分文件。

## 7. 给输出排队建立上限依据

**定位**　[JS 额度返还](../web/terminal.html#L435) · [pty-data](../web/terminal.html#L1054) · [Python 客户端](../web/pty-broker.py#L357) · [宿主输出上限](https://github.com/l0ng-ai/openidea/blob/v0.1.60/src/features/plugins/views/ptyBridge.ts#L198) · [宿主 ACK](https://github.com/l0ng-ai/openidea/blob/v0.1.60/src/features/plugins/views/ptyBridge.ts#L265)

当前 xterm 写入是异步的。页面在调用 `write` 后立即发送 `pty-ack` 并返还代理额度，通知识别在解析回调中进行。若输入速度长期高于解析速度，可能积压在 xterm 内部。是否真的积压需要先观测。

| 位置 | 当前计算单位与上限 | 约束 |
| --- | --- | --- |
| 宿主网页 PTY | 按 JS `data.length` 计，阈值 `256 << 10` | 已发未确认的数据也计入。超限可能终止会话 |
| Python 客户端 | 初始额度 64 KiB，最大 256 KiB，暂停读 socket 的阈值为 1 MiB + 256 KiB | 按字节返还，保留 NUL 转义与拆帧状态。读阈值不等于实际进程内存上限 |
| Python 服务端 | 最多保存最近 1 MiB 原始输出 | 重新附着时重放，影响恢复能回看的内容 |
| xterm | 原有 5000 行回滚，另有待解析内容 | 限制回滚行数不能直接限制待解析队列 |

### 7.1 第一阶段仅观测

在原写入点累计待解析字节数，写入回调开始时先扣回，再执行原有提前返回和通知扫描。使用独立的写入批次对象，每次重试或重建终端更换对象，旧回调只能扣减旧对象。只在采样时计算额外指标，代理路径复用编码结果，避免同一数据编码两次。

```js
// 在启动或重试时初始化 state.meter = { pending: 0, peak: 0 }。
const meter = state.meter;
const bytes = textEncoder.encode(data).length;
meter.pending += bytes;
meter.peak = Math.max(meter.peak, meter.pending);
state.terminal.write(data, () => {
  meter.pending -= bytes;
  if (meter !== state.meter || !data || state.ended) return;
  // 在这里保留原有 generation、pendingAsk、ANSI 状态和 feedCompletionText 逻辑。
});
// 观测阶段原来的 pty-ack 和 grantBrokerCredit 时序保持不变。
```

### 7.2 仅当持续积压时调整代理额度

1. 保持宿主 ACK 按当前 sequence 一次一确认。不要将它统一延迟到下一帧或 xterm 解析结束，否则宿主的等待队列可能先超限。
2. 只在 broker 路径尝试将 `grantBrokerCredit` 从原位置移到对应写入完成后。必须删除原同步返还点。用启动批次、会话 ID 和运行状态共同检查旧回调，重试也会复用 `main`。通知扫描失败不得永久扣住额度，使用 `finally` 处理仍有效的批次。
3. 观察隐藏标签是否仍持续触发解析回调。如果出现后台停顿、重连后卡住、吞吐显著下降或输出丢失，立即恢复原额度返还策略。直接启动路径没有 Python 额度，不能套用这个方案。
4. 单独检查末尾输出。当前 [finish](../web/terminal.html#L566) 会设置 `ended`，已排队的解析回调可能被提前跳过。如果确认存在尾部漏通知，区分“进程停止接收输入”和“当前批次输出排空”。先停止输入，待本批排空或到达有界超时后仅上报一次退出。显式关闭时作废旧批次，不补发旧通知。

**验收**　同量持续输出下待解析峰值下降，停止输出后能排空。后台授权提示、任务完成、重连重放和中文输入保持原有语义。无持续积压则只保留可关闭的观测，跳过协议调整。

## 8. 仅在代理占用得到确认后评估 Rust 重写

**定位**　[Python server](../web/pty-broker.py#L110) · [client](../web/pty-broker.py#L309) · [stop](../web/pty-broker.py#L500) · [启动与重试](../web/terminal.html#L474) · [代理标识](../src/lib.rs#L1740)

非 Windows 的代理路径通常包含一个客户端和一个持有 PTY 的服务端。服务端保留进程及输出，使拖动页面后仍能接入同一智能体。直接删掉它会改变行为。先确认解释器、回放缓存、CLI 和 Web 内容各占多少，再选择方案。

| 测量结果 | 动作 |
| --- | --- |
| 增量主要来自 CLI 或 Web 内容 | 停止代理重写，分别处理 CLI 配置或页面占用 |
| 主要是重放缓存，且用户可接受更短回看 | 单独比较 512 KiB 和 1 MiB，保留 1 MiB 默认值，核查重连画面完整性 |
| 多会话下 Python 常驻成本显著，且原生程序可以合规分发 | 建立独立 Rust 代理原型，与 Python 使用相同参数和输出量对比 |
| 无法确认分发、签名、用户安装或执行授权 | 保留现有代理，暂缓原生程序发布 |

Rust 代理应独立于 WASM 插件。先核对[官方打包说明](https://openidea.sh/zh/plugins/publishing/packaging)、[审核规则](https://openidea.sh/zh/plugins/publishing/policy)及目标平台要求。本文未确认市场允许随包分发原生程序。不能假定现有 Shell 授权自动覆盖独立的原生组件。

### 原型边界与兼容要求

- 保留 `client/server/stop` 三个命令和已有参数。先完成同一会话重连、单客户端接管、PTY 尺寸和退出转发，再考虑多会话共享服务。共享服务扩大故障范围，应独立评估。
- 保持 [socket 帧](../web/pty-broker.py#L89) 的 1 字节类型和 4 字节大端长度。D 表示输出，I 表示输入，R 携带两个大端 u16 尺寸，Q 表示结束。标准输入的 NUL 额度协议是另一层，不能混用。
- 保留重放窗口、发送超时和连接更替。正确处理部分读写、非阻塞写入剩余数据、子进程退出和终端模式恢复。仅显式停止或确认关闭时终止该进程组，断开连接不能直接杀死智能体。
- 跨版本使用独立的代理名称前缀，按会话保存代理类型。切换实现只对新会话生效。既有会话继续用启动时的代理执行重连和关闭。发生连接失败时沿用现有重试上限，禁止自动再开一个 CLI。

```rust
// 原型示意，仅编码服务端发给客户端的 D 帧头。负载由调用方随后完整写入。
fn output_header(payload_len: usize) -> Option<[u8; 5]> {
    if payload_len > (1 << 20) { return None; }
    let mut header = [0_u8; 5];
    header[0] = b'D';
    header[1..].copy_from_slice(&(payload_len as u32).to_be_bytes());
    Some(header)
}
```

**决策条件**　原型须在同平台、相同会话数下稳定降低代理独占内存，收益能在整个插件增量中观察到，且重连、关闭、输入和分发都满足要求。没有足够收益时继续维护 Python 实现。回退时只切换新会话的默认实现，保留旧代理至所属会话自然结束。

## 第一轮实施顺序与回退参考

| 批次 | 修改范围 | 独立回退点 |
| --- | --- | --- |
| A | 记录基线，完成 1、2 的调度与同轮查询复用 | 各自保留原调用路径，禁止两套周期任务同时工作 |
| B | 完成 3 的绘制合并与尺寸去重，再按采样决定局部扫描 | 先退局部扫描，再退合帧，保留原数据通道 |
| C | 分别实施 4、5、6，逐项记录消息、内存和写入变化 | 整表渲染、5000 行、仅错误即时日志 |
| D | 先做 7 的观测。队列问题和代理常驻问题分别决策 | 原额度返还与既有 Python 启动方式 |

每批只比较本批的主要指标。若空闲开销和多会话内存已经可接受，可在 C 后结束。无需为完成计划而引入新的原生依赖。
