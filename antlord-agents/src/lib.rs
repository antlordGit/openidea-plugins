//! antlord-agents：右侧边栏的会话面板。
//!
//! 用户配置若干 CLI 智能体（名称、命令、参数，例如 claude /
//! --dangerously-skip-permissions）；点 + 选中一个智能体后，插件在主体编辑器区域打开
//! 一个 Web Tab，页面内部实例化一个 PTY 并立即启动命令，同时在面板里记录一条会话。
//! 会话按项目隔离：每个项目根目录一个存储桶。

use std::collections::HashMap;
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use openidea_plugin::host;
use openidea_plugin::views::{
    Body, Button, TabPlacement, View, ViewEvent, Viewport, Views, WebTab, WebTabPatch,
};
use openidea_plugin::{Context, Error, Event, Invocation, NotificationAction, NotificationLevel, Plugin, register_plugin};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

/// 视图、配置对话框与存储键。
const VIEW: &str = "agent-sessions";
const DIALOG: &str = "agents-settings";
/// 带图标的智能体选择对话框。
const PICKER: &str = "agents-picker";
/// 最近会话快速切换对话框。
const RECENT: &str = "agents-recent";
const AGENTS_KEY: &str = "agents";
/// 快捷指令是全局配置（不按项目拆分）：所有终端页面共用同一份，顺序由拖动排定。
const QUICK_KEY: &str = "quick-commands";
/// 终端回滚行数（下次打开终端页面时生效）。
const SCROLLBACK_KEY: &str = "terminal:scrollback";
const DEFAULT_SCROLLBACK: u32 = 5_000;
/// 诊断日志开关：默认只记录失败类别，开启后额外记录详细链路日志。
const DIAGNOSTIC_LOG_KEY: &str = "terminal:diagnostic-log";
/// 快捷指令浮层拖到哪儿，所有终端页面共用同一个位置。
const QUICK_POSITION_KEY: &str = "quick-position";
/// 每个会话的命令历史（存用户发过的命令文本，终端关闭重开后恢复）。
const HISTORY_PREFIX: &str = "history:";
/// 每个会话最多保留多少条命令历史。
const HISTORY_LIMIT: usize = 500;
/// 每个会话最近通知过的任务完成记录；拖动分屏、标签跨窗口迁移会让终端页面
/// 重建并重放旧输出，同一次完成可能被识别多次，按完整完成状态行去重。
const COMPLETION_PREFIX: &str = "completion:";
/// 每个会话保留多少条任务完成记录。
const COMPLETION_LIMIT: usize = 32;
/// 每个会话的待用户操作提示去重记录；同一条授权/确认提示重放时不重复提醒。
const ATTENTION_PREFIX: &str = "attention:";
const ATTENTION_LIMIT: usize = 32;
/// 通知正文里完成标识最多保留多少字符。
const COMPLETION_SUMMARY_LIMIT: usize = 120;
/// 终端里粘贴图片时，图片先写进插件私有目录（不需要 fs.* 授权），再把路径输入终端。
const MAX_PASTED_IMAGE_BYTES: usize = 8 << 20;
/// 终端里粘贴的大段文本：写进插件私有目录的临时文本文件，再把路径输入终端。
const PASTED_TEXT_PREFIX: &str = "pasted-text-";
const MAX_PASTED_TEXT_BYTES: usize = 8 << 20;
/// 每天清理一次遗留的粘贴文本临时文件。
const PASTE_CLEANUP_TIMER: &str = "paste-cleanup-daily";
const PASTE_CLEANUP_KEY: &str = "pasted-text:last-cleanup";
const PASTE_CLEANUP_INTERVAL_MS: u64 = 24 * 60 * 60 * 1000;
const PASTE_TEXT_MAX_AGE_SECS: u64 = 24 * 60 * 60;
/// macOS：用 JXA 读 NSPasteboard，能拿到全部被复制的文件 URL。
/// AppleScript 的 `the clipboard as furl` 只拿第一个文件、`as list` 拿到的又是文件名字符串，
/// 多选会漏；NSPasteboard 才是唯一可靠的来源。非文件剪贴板返回空。
const MAC_CLIPBOARD_PATHS: &str = r#"osascript -l JavaScript -e 'ObjC.import("AppKit");
const pb = $.NSPasteboard.generalPasteboard;
const urls = pb.readObjectsForClassesOptions($([$.NSURL]), $({}));
const out = [];
if (urls) {
  for (let i = 0; i < urls.count; i++) {
    const url = urls.objectAtIndex(i);
    if (url.isFileURL) out.push(ObjC.unwrap(url.path));
  }
}
out.join("\n");' 2>/dev/null"#;
/// Windows：读资源管理器复制的文件列表，-STA 是访问剪贴板的要求。
const WINDOWS_CLIPBOARD_PATHS: &str = r#"powershell -NoProfile -STA -Command "Get-Clipboard -Format FileDropList | ForEach-Object { $_.FullName }""#;
/// Linux：freedesktop 剪贴板的 text/uri-list（X11 / Wayland 各一条命令）。
const X11_CLIPBOARD_PATHS: &str = "xclip -selection clipboard -t text/uri-list -o 2>/dev/null";
const WAYLAND_CLIPBOARD_PATHS: &str = "wl-paste --type text/uri-list 2>/dev/null";
const SESSIONS_PREFIX: &str = "sessions:";
/// 透明 PTY 代理：Web Tab 因拖动重建时，代理保留智能体 PTY 并让新页面重新连接。
/// 名字里带协议版本：代理脚本/帧格式不兼容时改这里，旧版本残留的服务端就再也不会被接管。
const BROKER_PREFIX: &str = "antlord2-";
const BROKER_SCRIPT_NAME: &str = "pty-broker.py";
const BROKER_SCRIPT: &str = include_str!("../web/pty-broker.py");
/// 新会话的标题；主体区域标签页只显示这个纯标题。
const NEW_TITLE: &str = "新会话";
/// 每个会话对应一个主体区域 Web Tab；页面内部只持有这一个 PTY。
const WEB_TAB_ID: &str = "agent-terminal";
/// 监听运行中终端的定时器 id 前缀；实际 id 为 `watch:<项目桶>`，各项目互不干扰。
const WATCH_TIMER_PREFIX: &str = "watch:";
/// 缺少 SID 的运行会话：首次约 1 秒，未命中按 2、4、8、15 秒退避。
const ID_BACKOFF_MS: [u64; 5] = [1_000, 2_000, 4_000, 8_000, 15_000];
/// 已绑定 SID 的标题检查：初始 4 秒，连续无变化后逐步放宽到 15 秒。
const TITLE_INTERVALS_MS: [u64; 3] = [4_000, 8_000, 15_000];
/// 刚改名的会话短暂跳过旧标题文件回读，避免旧值把新标题覆盖回去。
const RENAME_GRACE_MS: u64 = 5_000;
/// 手动刷新连续点击的合并窗口。
const REFRESH_MERGE_MS: u64 = 400;
/// 等 Web Tab / 选择对话框完成切换后，再次激活终端标签，确保宿主键盘焦点落到终端。
const FOCUS_TIMER: &str = "focus-terminal";
/// 探测运行中会话的 Web Tab 是否仍然存活。
const PROBE_TIMER: &str = "probe-terminal";
/// 给新挂载的智能体进程留出启动并输出首屏的时间，再判定探活失败。
const PROBE_DELAY_MS: u32 = 1_500;
/// claude 把 `/rename` 的结果写在 <slug>/<会话 id>/custom-title.json。
const CLAUDE_TITLE: &str = "sed -n 's/.*\"customTitle\"[^\"]*\"\\([^\"]*\\)\".*/\\1/p' ~/.claude/projects/{slug}/{sid}/custom-title.json 2>/dev/null | head -1";
/// codebuddy 是同源的格式，只是目录不同。
const CODEBUDDY_TITLE: &str = "sed -n 's/.*\"customTitle\"[^\"]*\"\\([^\"]*\\)\".*/\\1/p' ~/.codebuddy/projects/{bare}/{sid}/custom-title.json 2>/dev/null | head -1";

/// 内置的智能体识别：按命令名找到「取会话 id 的命令」和「恢复参数」。
/// 会话 id 由智能体自己分配，插件只负责去它的存储里取，不写死、不配置。
struct AgentProfile {
    /// 输出最后一行是会话 id 的 shell 命令，支持 {slug} / {bare} / {root}。
    id_command: &'static str,
    /// 重启已停止会话时的参数模板，{id} 换成拿到的会话 id。
    resume_args: &'static str,
    /// 读智能体当前会话标题的 shell 命令（stdout 最后一行），不支持就是 None。
    title_command: Option<&'static str>,
}

/// 按命令名识别智能体，返回内置的 id 命令与恢复参数；不认识的返回 None（只能按原命令重启）。
fn profile_for(program: &str) -> Option<AgentProfile> {
    let file = program.rsplit(['/', '\\']).next()?.trim();
    let file = file
        .strip_suffix(".exe")
        .or_else(|| file.strip_suffix(".cmd"))
        .unwrap_or(file);
    match file.to_ascii_lowercase().as_str() {
        "claude" | "claude-code" => Some(AgentProfile {
            id_command: "for f in $(ls -t ~/.claude/projects/{slug}/*.jsonl 2>/dev/null); do echo \"$(stat -f %m \"$f\" 2>/dev/null || stat -c %Y \"$f\") $(basename \"$f\" .jsonl)\"; done",
            resume_args: "--resume {id}",
            title_command: Some(CLAUDE_TITLE),
        }),
        "codebuddy" | "codebuddy-code" => Some(AgentProfile {
            id_command: "for f in $(ls -t ~/.codebuddy/projects/{bare}/*.jsonl 2>/dev/null); do echo \"$(stat -f %m \"$f\" 2>/dev/null || stat -c %Y \"$f\") $(basename \"$f\" .jsonl)\"; done",
            resume_args: "-r {id}",
            title_command: Some(CODEBUDDY_TITLE),
        }),
        "codex" => Some(AgentProfile {
            // Codex 会话目录跨项目共享：先按日期范围缩小候选，再读取会话元数据里的 cwd 校验归属。
            // 无法确认归属时不输出候选，保留未绑定状态走恢复确认流程。
            id_command: "d0=$(date -v-1d +%Y/%m/%d 2>/dev/null || date -d yesterday +%Y/%m/%d 2>/dev/null); d1=$(date +%Y/%m/%d); d2=$(date -v+1d +%Y/%m/%d 2>/dev/null || date -d tomorrow +%Y/%m/%d 2>/dev/null); root={root}; root=${root%/}; for f in $(ls -t ~/.codex/sessions/$d0/rollout-*.jsonl ~/.codex/sessions/$d1/rollout-*.jsonl ~/.codex/sessions/$d2/rollout-*.jsonl 2>/dev/null); do cwd=$(sed -n '1s/.*\"cwd\"[[:space:]]*:[[:space:]]*\"\\([^\"]*\\)\".*/\\1/p' \"$f\" | head -1); [ \"${cwd%/}\" = \"$root\" ] || continue; echo \"$(stat -f %m \"$f\" 2>/dev/null || stat -c %Y \"$f\") $(echo \"$f\" | sed -E 's/.*-([0-9a-f-]{36})\\.jsonl$/\\1/')\"; done",
            resume_args: "resume {id}",
            title_command: None,
        }),
        "mcode" => Some(AgentProfile {
            id_command: "for f in $(ls -t ~/.minimax/v2/sessions/*/*/*/*/manifest.json 2>/dev/null | head -40); do t=$(sed -n 's/.*\"sessionId\"[^\"]*\"\\([^\"]*\\)\".*/\\1/p' \"$f\" | head -1); [ -n \"$t\" ] && echo \"$(stat -f %m \"$f\" 2>/dev/null || stat -c %Y \"$f\") $t\"; done",
            resume_args: "--session {id}",
            title_command: None,
        }),
        _ => None,
    }
}

/// 面板页里等待注入数据的占位符。
const DATA_SLOT: &str = "/*__PANEL_DATA__*/";
const PANEL_HTML: &str = include_str!("../web/panel.html");

/// 一个可启动的 CLI 智能体。
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
struct Agent {
    #[serde(default)]
    id: String,
    #[serde(default)]
    name: String,
    #[serde(default)]
    command: String,
    /// 用户原样填写的参数串，启动时按 shell 规则拆分。
    #[serde(default)]
    args: String,
    /// 插件包内的相对 SVG 路径，或上传后保存的 PNG 数据 URI。
    #[serde(default)]
    icon: String,
    /// 触发消息通知的关键字（每行一个关键字，任意一行在终端输出里出现就立即通知）。
    #[serde(default)]
    notify_pattern: String,
    /// 需要用户操作的关键字（每行一个关键字，任意一行命中就标为需要操作并通知）。
    #[serde(default)]
    action_pattern: String,
}

/// 一条快捷指令：终端页面底部的胶囊按钮，点一下就把内容输入终端并回车执行。
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
struct QuickCommand {
    #[serde(default)]
    id: String,
    /// 胶囊上显示的名称。
    #[serde(default)]
    name: String,
    /// 点击后输入终端的完整命令内容。
    #[serde(default)]
    content: String,
    /// 未启用的指令不会出现在终端页面，但仍然保留在配置里。
    #[serde(default = "default_enabled")]
    enabled: bool,
}

/// 老配置里没有这个字段时按「启用」处理。
fn default_enabled() -> bool {
    true
}

/// 老标签参数里没有回滚行数时使用默认值。
fn default_scrollback() -> u32 {
    DEFAULT_SCROLLBACK
}

/// 只接受设置页提供的三档回滚行数。
fn parse_scrollback(value: &Value) -> Option<u32> {
    match value.as_u64()? {
        n @ (1_000 | 2_000 | 5_000) => Some(n as u32),
        _ => None,
    }
}

fn load_scrollback() -> u32 {
    host::storage::get(SCROLLBACK_KEY)
        .ok()
        .flatten()
        .and_then(|raw| raw.trim().parse::<u32>().ok())
        .filter(|rows| matches!(rows, 1_000 | 2_000 | 5_000))
        .unwrap_or(DEFAULT_SCROLLBACK)
}

fn save_scrollback(rows: u32) -> Result<(), Error> {
    host::storage::set(SCROLLBACK_KEY, &rows.to_string())
}

fn diagnostic_log_enabled() -> bool {
    host::storage::get(DIAGNOSTIC_LOG_KEY)
        .ok()
        .flatten()
        .is_some_and(|raw| raw.trim() == "true")
}

fn save_diagnostic_log(enabled: bool) -> Result<(), Error> {
    host::storage::set(DIAGNOSTIC_LOG_KEY, if enabled { "true" } else { "false" })
}

/// 快捷指令浮层的位置：相对终端页面左上角的 CSS 像素。
#[derive(Clone, Copy, Debug, Default, Serialize, Deserialize)]
struct QuickPosition {
    #[serde(default)]
    left: f64,
    #[serde(default)]
    top: f64,
}

/// Web Tab 页面启动参数。
#[derive(Clone, Debug, Serialize, Deserialize)]
struct TerminalTabParams {
    session_id: String,
    program: String,
    args: Vec<String>,
    title: String,
    shells: Vec<String>,
    /// 打开页面时就已经启用的快捷指令；页面还会用 quick-load 再拉一次最新的。
    #[serde(default)]
    quick: Vec<QuickCommand>,
    /// 浮层上次被拖到的位置；没拖过就是 None（默认停在右下角）。
    #[serde(default)]
    quick_position: Option<QuickPosition>,
    /// 透明 PTY 代理的稳定会话名。
    #[serde(default)]
    broker_id: String,
    /// 透明 PTY 代理脚本路径。
    #[serde(default)]
    broker_script: String,
    /// 面板显示的会话短号；代理用它给智能体进程命名（openidea-agents-<短号>）。
    #[serde(default)]
    label_token: String,
    /// 这个智能体的通知关键字（每行一个）；为空时终端页使用默认关键字。
    #[serde(default)]
    notify_pattern: String,
    /// 这个智能体的需要用户操作关键字（每行一个）；为空时终端页使用默认关键字。
    #[serde(default)]
    action_pattern: String,
    /// 终端回滚行数；下次打开终端页面时生效。
    #[serde(default = "default_scrollback")]
    scrollback: u32,
    /// 是否输出详细诊断日志。
    #[serde(default)]
    diagnostic_log: bool,
}

/// 面板里的一条会话，按项目存储。
#[derive(Clone, Debug, Serialize, Deserialize)]
struct Session {
    id: String,
    /// 所属项目根目录；旧会话为空，下次保存时按当前项目回填。
    #[serde(default)]
    project_root: String,
    /// 列表里的标题，固定为「新会话」。
    title: String,
    /// 智能体显示名。
    #[serde(default)]
    agent: String,
    /// 创建会话时使用的 SVG 路径或 PNG 数据 URI。
    #[serde(default)]
    icon: String,
    #[serde(default)]
    command: String,
    #[serde(default)]
    args: String,
    /// 创建时间（Unix 毫秒），面板里显示在标题下方。
    #[serde(default)]
    created_ms: u64,
    /// 最近一次打开/聚焦这个会话的时间（Unix 毫秒），「最近会话」按它排序。
    /// 老会话没有这个字段时退回 created_ms。
    #[serde(default)]
    used_ms: u64,
    /// true 表示正在运行，false 表示已停止。
    #[serde(default)]
    running: bool,
    /// 最近一轮任务是否已经完成（进程仍在运行时用于展示「已完成」状态）。
    #[serde(default)]
    task_done: bool,
    /// 智能体是否正在等待用户确认/输入（展示「需要操作」状态）。
    #[serde(default)]
    needs_action: bool,
    /// 终端会话键：重新用同一个键打开会聚焦已有终端。
    #[serde(default)]
    key: String,
    /// 宿主给这个终端窗口的操作 id（open_terminal_session 的返回值），唯一标识它。
    #[serde(default)]
    op: String,
    /// 插件为这次会话生成的 CLI 会话 id（--session-id 传进去的那一个）。
    #[serde(default)]
    sid: String,
}

/// 单个项目桶的标题同步调度状态。
#[derive(Default)]
struct WatchState {
    /// 已成功安排的宿主定时器绝对到期时间（毫秒）。
    scheduled_due: Option<u64>,
    /// 下一次探测 SID 的到期时间。
    id_due: Option<u64>,
    /// 下一次读取标题的到期时间。
    title_due: Option<u64>,
    /// 当前 SID 探测退避档位。
    id_step: usize,
    /// 当前标题检查间隔档位。
    title_step: usize,
}

#[derive(Default)]
pub struct AgentPanel {
    /// 手动刷新合并时间戳。
    last_refresh_ms: u64,
    /// 各项目桶的标题同步调度。
    watch: std::collections::HashMap<String, WatchState>,
    /// 刚改名的会话 key -> (新标题, 宽限期截止毫秒)。
    recent_renames: std::collections::HashMap<String, (String, u64)>,
    /// 正常通知类事件只在内存计数，不逐条写盘。
    notify_starts: u64,
    notify_done: u64,
    notify_action: u64,
    /// 待延迟聚焦的 Web Tab key；新建/重开会话时写入，定时器触发后清空。
    pending_focus_key: Option<String>,
    /// 正在等待终端 pong 的会话 key；收到回应就不重启，超时才按停止会话恢复。
    pending_probe_key: Option<String>,
    /// 每个会话 key 最近已知的终端页面实例标识（页面启动时生成）。
    page_instances: std::collections::HashMap<String, String>,
    /// 等待延迟清理的透明代理会话；宽限期内通过带请求标识的探活确认页面是否仍在。
    pending_broker_quits: Vec<BrokerQuit>,
}

/// 标签关闭后等待清理的代理会话状态。
struct BrokerQuit {
    key: String,
    /// 关闭时已知的页面实例；用于判断是否是同一个旧页面。
    known_instance: Option<String>,
    /// 下一次检查/发送探活的绝对时间。
    next_check_ms: u64,
    /// 当前这一轮探活的唯一请求标识。
    probe_id: Option<String>,
    /// 已发送的探活次数（有界复核）。
    attempts: u32,
}

impl Plugin for AgentPanel {
    fn activate(&mut self, _ctx: &Context) -> Result<(), Error> {
        // 每天清理一次遗留的粘贴文本临时文件；activate 时先检查是否已到清理时间。
        // 定时器会在有项目上下文的事件中执行遗留临时文件清理。
        let _ = _ctx;
        let _ = host::schedule(PASTE_CLEANUP_TIMER, PASTE_CLEANUP_INTERVAL_MS as u32);
        Ok(())
    }

    fn run_command(
        &mut self,
        id: &str,
        ctx: &Invocation,
        arg: Option<&str>,
    ) -> Result<Option<String>, Error> {
        match id {
            "new" => {
                self.pick_agent(ctx)?;
                Ok(None)
            }
            "configure" => {
                host::reveal_view(DIALOG)?;
                Ok(None)
            }
            "open" => {
                host::reveal_view(VIEW)?;
                Ok(None)
            }
            // 通知按钮/终端页点击后聚焦对应会话的终端窗口。
            "focus-terminal" => {
                if let Some(reference) = arg.map(str::trim).filter(|text| !text.is_empty()) {
                    self.focus_terminal_reference(reference, ctx);
                }
                Ok(None)
            }
            "recent" => {
                self.open_recent(ctx)?;
                Ok(None)
            }
            other => Err(Error::NotFound(other.into())),
        }
    }

    fn handle_events(&mut self, events: &[Event], ctx: &Invocation) {
        let mut changed = false;
        let mut lifecycle = false;
        let mut handled_watch_timer = false;
        let mut other_event = false;
        for event in events {
            if let Event::Timer(id) = event {
                if id.starts_with(WATCH_TIMER_PREFIX) {
                    self.handle_watch_timer(id, ctx);
                    handled_watch_timer = true;
                } else if id == BROKER_QUIT_TIMER {
                    self.flush_broker_quits();
                } else if id == FOCUS_TIMER {
                    self.refocus_pending_terminal(ctx);
                } else if id == PROBE_TIMER {
                    self.recover_unresponsive_terminal(ctx);
                } else if id == PASTE_CLEANUP_TIMER {
                    run_paste_cleanup_now(ctx);
                    let _ = host::schedule(PASTE_CLEANUP_TIMER, PASTE_CLEANUP_INTERVAL_MS as u32);
                }
                continue;
            }
            other_event = true;
            let Event::Other { kind, data } = event else {
                continue;
            };
            if kind == "tab-closed" {
                if let Some(key) = json_string_field(data, "key") {
                    changed |= self.note_tab_closed(&key, ctx);
                    lifecycle = true;
                }
            } else if kind == "tab-message" {
                let Some(key) = json_string_field(data, "key") else {
                    continue;
                };
                let Some(text) = json_string_field(data, "text") else {
                    continue;
                };
                if let Ok(message) = serde_json::from_str::<Value>(&text) {
                    match message["op"].as_str() {
                        Some("session-exit") => {
                            changed |= mark_session_stopped(ctx, &key);
                            lifecycle = true;
                        }
                        Some("global-search") => open_global_search(&key),
                        Some("search-everywhere") => open_search_everywhere(&key),
                        Some("recent-sessions") => {
                            let _ = self.open_recent(ctx);
                        }
                        Some("session-used") => {
                            mark_session_used(ctx, &key);
                        }
                        Some("ide-shortcut") => {
                            if let Some(command) = json_string_field(data, "command") {
                                run_ide_command(&key, &command, "IDE 功能");
                            }
                        }
                        Some("rename") => {
                            if let Some(title) = message["title"].as_str() {
                                let _ = self.rename_by_key(&key, title, ctx);
                            }
                        }
                        Some("task-done") => {
                            self.notify_done += 1;
                            notify_task_done(&key, &message, ctx);
                            flush_panel_debug_log();
                        }
                        Some("needs-action") => {
                            self.notify_action += 1;
                            notify_needs_action(&key, &message, ctx);
                            flush_panel_debug_log();
                        }
                        _ => {}
                    }
                }
            }
        }
        if changed {
            push_sessions(ctx);
        }
        // 纯 watch 定时事件已在 handle_watch_timer 中按当前快照安排下一轮，不再重复读取。
        if !handled_watch_timer || other_event || lifecycle {
            self.schedule_watch(ctx, lifecycle);
        }
    }
}

/// 在终端页面按下 IDE 快捷键时，执行对应的 IDE 动作。
/// 执行 IDE 动作需要 `ide.commands` 权限；未授权或执行失败时在终端底部给出提示。
fn run_ide_command(key: &str, command: &str, label: &str) {
    if host::execute_command(command, None).is_err() {
        let message = format!(
            r#"{{"op":"toast","message":"无法打开{}，请在设置 › 插件中允许 antlord-agents 运行 IDE 命令。","tone":"error"}}"#,
            label
        );
        let _ = host::post_tab_message(WEB_TAB_ID, key, &message);
    }
}

fn open_global_search(key: &str) {
    run_ide_command(key, "find.inPath", "全局搜索");
}

/// 终端页面双击 Shift 时执行 OpenIDE 的「Search Everywhere」动作。
fn open_search_everywhere(key: &str) {
    run_ide_command(key, "navigate.searchEverywhere", "全局搜索");
}

/// Web Tab 自己拥有 PTY；页面发出退出消息或标签被用户关闭时更新面板状态。
fn mark_session_running(ctx: &Invocation, key: &str) -> bool {
    let mut sessions = load_sessions(ctx);
    let Some(session) = sessions.iter_mut().find(|s| s.key == key) else {
        return false;
    };
    if session.running {
        return false;
    }
    session.running = true;
    session.task_done = false;
    session.needs_action = false;
    let _ = save_sessions(ctx, &sessions);
    true
}

fn mark_session_stopped(ctx: &Invocation, key: &str) -> bool {
    let mut sessions = load_sessions(ctx);
    let Some(session) = sessions.iter_mut().find(|s| s.key == key) else {
        return false;
    };
    if !session.running && !session.task_done && !session.needs_action {
        return false;
    }
    session.running = false;
    session.task_done = false;
    session.needs_action = false;
    let _ = save_sessions(ctx, &sessions);
    true
}

/// 终端里出现任务完成标识：把仍在运行的会话标成「已完成」。
fn mark_session_task_done(ctx: &Invocation, key: &str) -> bool {
    let mut sessions = load_sessions(ctx);
    let Some(session) = sessions.iter_mut().find(|s| s.key == key) else {
        return false;
    };
    if !session.running || (session.task_done && !session.needs_action) {
        return false;
    }
    session.task_done = true;
    session.needs_action = false;
    save_sessions(ctx, &sessions).is_ok()
}

/// 终端里出现授权/确认提示：把会话标成「需要操作」。
fn mark_session_needs_action(ctx: &Invocation, key: &str) -> bool {
    let mut sessions = load_sessions(ctx);
    let Some(session) = sessions.iter_mut().find(|s| s.key == key) else {
        return false;
    };
    if !session.running || (session.needs_action && !session.task_done) {
        return false;
    }
    session.needs_action = true;
    session.task_done = false;
    save_sessions(ctx, &sessions).is_ok()
}

/// 用户提交了新输入：把「已完成」或「需要操作」的会话重新标记为「运行中」。
fn mark_session_task_running(ctx: &Invocation, key: &str) -> bool {
    let mut sessions = load_sessions(ctx);
    let Some(session) = sessions.iter_mut().find(|s| s.key == key) else {
        return false;
    };
    if !session.running || (!session.task_done && !session.needs_action) {
        return false;
    }
    session.task_done = false;
    session.needs_action = false;
    save_sessions(ctx, &sessions).is_ok()
}

/// 会话最近一次使用时间：老记录没有 used_ms 时按创建时间算。
fn session_used_ms(session: &Session) -> u64 {
    if session.used_ms > 0 {
        session.used_ms
    } else {
        session.created_ms
    }
}

/// 终端页面获得焦点或重新可见时，更新会话的最近使用时间。
/// 一秒内重复的焦点事件只记一次，避免来回切窗口时反复写存储。
fn mark_session_used(ctx: &Invocation, key: &str) -> bool {
    let mut sessions = load_sessions(ctx);
    let Some(index) = sessions.iter().position(|s| s.key == key) else {
        return false;
    };
    let now = now_ms();
    if now.saturating_sub(session_used_ms(&sessions[index])) < 1_000 {
        return false;
    }
    sessions[index].used_ms = now;
    save_sessions(ctx, &sessions).is_ok()
}

/// 从宿主事件的 JSON 中读取字符串字段。
fn json_string_field(data: &str, field: &str) -> Option<String> {
    serde_json::from_str::<Value>(data)
        .ok()?
        .get(field)?
        .as_str()
        .map(str::to_owned)
}

/// 判断当前项目快照还有哪些标题同步工作要做：缺少 SID 的探测、已绑定 SID 的标题读取。
fn sync_work(sessions: &[Session]) -> (bool, bool) {
    let (mut need_id, mut need_title) = (false, false);
    for session in sessions.iter().filter(|session| session.running) {
        let Some(profile) = profile_for(&session.command) else {
            continue;
        };
        need_id |= session.sid.is_empty();
        need_title |= !session.sid.is_empty() && profile.title_command.is_some();
    }
    (need_id, need_title)
}

/// 每个项目桶独立的定时器 id，避免一个项目的调度影响另一个项目。
fn watch_timer_id(root: Option<&str>) -> String {
    format!("{WATCH_TIMER_PREFIX}{}", bucket_key(root))
}

/// 安排宿主定时器；已有更早且未到期的安排时不重复推迟。
fn arm_watch_state(
    state: &mut WatchState,
    timer_id: &str,
    due: u64,
    now: u64,
) -> Result<(), Error> {
    if state
        .scheduled_due
        .is_some_and(|old| old > now && old <= due)
    {
        return Ok(());
    }
    let delay = due.saturating_sub(now).clamp(250, 86_400_000) as u32;
    host::schedule(timer_id, delay)?;
    state.scheduled_due = Some(now.saturating_add(u64::from(delay)));
    Ok(())
}

impl AgentPanel {
    /// 按当前项目会话快照重新计算调度；`reset` 用于新建、恢复、重新附着等生命周期事件。
    fn schedule_watch(&mut self, ctx: &Invocation, reset: bool) {
        let root = project_root(ctx);
        let sessions = load_sessions(ctx);
        let timer_id = watch_timer_id(root.as_deref());
        self.schedule_watch_for(&timer_id, &sessions, reset);
    }

    fn schedule_watch_for(&mut self, timer_id: &str, sessions: &[Session], reset: bool) {
        let now = now_ms();
        let (need_id, need_title) = sync_work(sessions);
        if !need_id && !need_title {
            self.watch.remove(timer_id);
            let _ = host::cancel_schedule(timer_id);
            return;
        }
        if reset {
            let _ = host::cancel_schedule(timer_id);
            self.watch.remove(timer_id);
        }
        let state = self.watch.entry(timer_id.to_owned()).or_default();
        if reset {
            state.scheduled_due = None;
            state.id_due = None;
            state.title_due = None;
            state.id_step = 0;
            state.title_step = 0;
        }
        if need_id {
            if state.id_due.is_none() {
                state.id_step = 0;
                state.id_due = Some(now.saturating_add(ID_BACKOFF_MS[0]));
            }
        } else {
            state.id_due = None;
            state.id_step = 0;
        }
        if need_title {
            if state.title_due.is_none() {
                state.title_step = 0;
                state.title_due = Some(now.saturating_add(TITLE_INTERVALS_MS[0]));
            }
        } else {
            state.title_due = None;
            state.title_step = 0;
        }
        let Some(due) = state.id_due.into_iter().chain(state.title_due).min() else {
            return;
        };
        if let Err(error) = arm_watch_state(state, timer_id, due, now) {
            state.scheduled_due = None;
            append_panel_log(&format!("watch schedule failed id={timer_id}: {error}"));
        }
    }

    fn handle_watch_timer(&mut self, timer_id: &str, ctx: &Invocation) {
        let root = project_root(ctx);
        let current_id = watch_timer_id(root.as_deref());
        if timer_id != current_id {
            self.watch.remove(timer_id);
            return;
        }
        let now = now_ms();
        self.recent_renames
            .retain(|_, (_, until)| *until > now);
        let (run_id, run_title) = {
            let state = self.watch.entry(timer_id.to_owned()).or_default();
            state.scheduled_due = None;
            (
                state.id_due.is_some_and(|due| due <= now),
                state.title_due.is_some_and(|due| due <= now),
            )
        };
        if !run_id && !run_title {
            let sessions = load_sessions(ctx);
            self.schedule_watch_for(timer_id, &sessions, false);
            return;
        }
        let mut sessions = load_sessions(ctx);
        let result = sync_sessions(
            ctx,
            root.as_deref(),
            &mut sessions,
            run_id,
            run_title,
            &mut self.recent_renames,
            now,
        );
        if result.title_changed {
            push_sessions_from(ctx, &sessions);
        }
        let (need_id, need_title) = sync_work(&sessions);
        let state = self.watch.entry(timer_id.to_owned()).or_default();
        if run_id {
            if need_id {
                state.id_step = (state.id_step + 1).min(ID_BACKOFF_MS.len() - 1);
                state.id_due = Some(now.saturating_add(ID_BACKOFF_MS[state.id_step]));
            } else {
                state.id_due = None;
                state.id_step = 0;
            }
        } else if !need_id {
            state.id_due = None;
            state.id_step = 0;
        }
        if run_title {
            if need_title {
                if result.title_changed {
                    state.title_step = 0;
                } else {
                    state.title_step = (state.title_step + 1).min(TITLE_INTERVALS_MS.len() - 1);
                }
                state.title_due = Some(now.saturating_add(TITLE_INTERVALS_MS[state.title_step]));
            } else {
                state.title_due = None;
                state.title_step = 0;
            }
        } else if !need_title {
            state.title_due = None;
            state.title_step = 0;
        }
        if need_id && state.id_due.is_none() {
            state.id_step = 0;
            state.id_due = Some(now.saturating_add(ID_BACKOFF_MS[0]));
        }
        if need_title && state.title_due.is_none() {
            state.title_step = 0;
            state.title_due = Some(now.saturating_add(TITLE_INTERVALS_MS[0]));
        }
        let Some(due) = state.id_due.into_iter().chain(state.title_due).min() else {
            self.watch.remove(timer_id);
            return;
        };
        if let Err(error) = arm_watch_state(state, timer_id, due, now) {
            state.scheduled_due = None;
            append_panel_log(&format!("watch schedule failed id={timer_id}: {error}"));
        }
        flush_panel_debug_log();
    }

    /// 手动刷新：主动核对一次并推送最新快照，连续点击在短时间内合并。
    fn refresh_sessions(&mut self, ctx: &Invocation) {
        let now = now_ms();
        if now.saturating_sub(self.last_refresh_ms) < REFRESH_MERGE_MS {
            return;
        }
        self.last_refresh_ms = now;
        let root = project_root(ctx);
        let mut sessions = load_sessions(ctx);
        let _ = sync_sessions(
            ctx,
            root.as_deref(),
            &mut sessions,
            true,
            true,
            &mut self.recent_renames,
            now,
        );
        push_sessions_from(ctx, &sessions);
        let timer_id = watch_timer_id(root.as_deref());
        self.schedule_watch_for(&timer_id, &sessions, true);
    }
}

impl Views for AgentPanel {
    fn render(
        &mut self,
        view: &str,
        _viewport: Option<Viewport>,
        ctx: &Invocation,
    ) -> Result<View, Error> {
        if view == DIALOG || view == PICKER || view == RECENT {
            // 配置、选择和最近会话对话框都是 web 页，框架不会问这里；旧宿主万一问了也不报错。
            return Ok(View::message(""));
        }
        if view != VIEW {
            return Err(Error::NotFound(view.into()));
        }
        // 先从会话快照生成 HTML；首屏不再同步执行标题读取，只安排后续检查。
        let sessions = load_sessions(ctx);
        let data = panel_data_from(ctx, &sessions);
        let html = PANEL_HTML.replace(DATA_SLOT, &script_json(&data.to_string()));
        let timer_id = watch_timer_id(project_root(ctx).as_deref());
        self.schedule_watch_for(&timer_id, &sessions, false);
        Ok(View::new(Body::Html(html))
            .button(Button::new("configure", "配置智能体").icon("settings"))
            .button(Button::new("recent", "最近会话").icon("history"))
            .button(Button::new("refresh", "刷新").icon("refresh"))
            .button(Button::new("new", "新建会话").icon("plus")))
    }

    fn handle(&mut self, view: &str, event: ViewEvent, ctx: &Invocation) -> Result<(), Error> {
        match view {
            VIEW => match event {
                ViewEvent::Button(button) if button == "new" => self.pick_agent(ctx),
                ViewEvent::Button(button) if button == "configure" => host::reveal_view(DIALOG),
                ViewEvent::Button(button) if button == "recent" => self.open_recent(ctx),
                ViewEvent::Button(button) if button == "refresh" => {
                    self.refresh_sessions(ctx);
                    Ok(())
                }
                ViewEvent::Button(button) if button == "select-all" => {
                    // 选中状态在面板页里，让它自己全选/取消全选。
                    let _ = host::post_view_message(VIEW, r#"{"op":"select-all"}"#);
                    Ok(())
                }
                ViewEvent::Message(text) => self.panel_message(&text, ctx),
                _ => Ok(()),
            },
            WEB_TAB_ID => {
                if let Some(key) = event.tab_closed() {
                    // 用户直接关闭主体区域的 Web Tab 时，宿主会杀掉该 Tab 的 PTY 并派发
                    // tab-closed。这里立即把对应会话标记为已停止并刷新面板；即便 key
                    // 匹配不到（例如会话刚被删除），也推一次数据，保证面板不残留“运行中”。
                    // 透明代理会话延迟清理；若页面很快重新附着（探活重开或拖动），则保留原进程。
                    let _ = self.note_tab_closed(&key, ctx);
                    push_sessions(ctx);
                    self.schedule_watch(ctx, true);
                    return Ok(());
                }
                if let Some(message) = event.tab_message() {
                    if let Ok(value) = serde_json::from_str::<Value>(&message.text) {
                        match value["op"].as_str() {
                            Some("terminal-bootstrap") => {
                                let instance = value["instance"].as_str();
                                self.broker_seen(&message.key, instance, ctx);
                                self.cancel_broker_quit_on_bootstrap(&message.key, instance);
                                let fallback_program =
                                    value["program"].as_str().unwrap_or_default();
                                let fallback_args = value["args"]
                                    .as_array()
                                    .map(|items| {
                                        items
                                            .iter()
                                            .filter_map(Value::as_str)
                                            .map(str::to_owned)
                                            .collect::<Vec<_>>()
                                    })
                                    .unwrap_or_default();
                                self.bootstrap_terminal(
                                    &message.key,
                                    fallback_program,
                                    fallback_args,
                                    ctx,
                                );
                                self.schedule_watch(ctx, true);
                            }
                            Some("session-exit") => {
                                if mark_session_stopped(ctx, &message.key) {
                                    push_sessions(ctx);
                                }
                                self.schedule_watch(ctx, true);
                                flush_panel_debug_log();
                            }
                            // 运行中的页面回应探活：确认终端还活着，不走恢复/--resume。
                            Some("terminal-pong") | Some("terminal-ready") => {
                                self.broker_seen(&message.key, value["instance"].as_str(), ctx);
                                if let Some(probe) = value["probe"].as_str() {
                                    self.confirm_broker_alive(&message.key, probe);
                                }
                                if self.pending_probe_key.as_deref() == Some(message.key.as_str()) {
                                    self.pending_probe_key = None;
                                    host::cancel_schedule(PROBE_TIMER);
                                }
                                self.schedule_watch(ctx, false);
                            }
                            // 终端页面自己的诊断行：默认只记录失败类别，详细链路日志由开关控制。
                            Some("terminal-log") => handle_terminal_log(&value),
                            Some("rename") => {
                                if let Some(title) = value["title"].as_str() {
                                    self.rename_by_key(&message.key, title, ctx)?;
                                }
                            }
                            // 终端里的全局搜索快捷键：调用 IDE 自带的「在文件中查找」。
                            Some("global-search") => open_global_search(&message.key),
                            // 终端里双击 Shift：调用 IDE 自带的「Search Everywhere」。
                            Some("search-everywhere") => open_search_everywhere(&message.key),
                            // 终端里按 ⌘E：打开插件的「最近会话」快速切换。
                            Some("recent-sessions") => {
                                let _ = self.open_recent(ctx);
                            }
                            // 终端页面获得焦点/重新可见：把会话标记为最近使用过。
                            Some("session-used") => {
                                mark_session_used(ctx, &message.key);
                            }
                            // 终端里的其它 OpenIDE 快捷键：调用对应的 IDE 动作。
                            Some("ide-shortcut") => {
                                if let Some(command) = value["command"].as_str() {
                                    run_ide_command(&message.key, command, "IDE 功能");
                                }
                            }
                            // 只有终端确认提交后才恢复运行。原始 PTY 输入还包括导航和自动应答。
                            Some("session-input") => {
                                self.notify_starts += 1;
                                if mark_session_task_running(ctx, &message.key) {
                                    push_sessions(ctx);
                                }
                            }
                            // 终端页面打开或重新获得焦点时，拉一次最新的快捷指令。
                            Some("quick-load") => {
                                let payload = quick_commands_message();
                                let _ = host::post_tab_message(WEB_TAB_ID, &message.key, &payload);
                            }
                            // 终端页面拖动排序：按页面给出的顺序保存，再广播给所有终端。
                            Some("quick-reorder") => {
                                let ids = string_list(&value["ids"]);
                                if let Err(error) = reorder_quick_commands(&ids) {
                                    // 保存失败：先把当前已保存顺序回传给发起页，再上报错误。
                                    let payload = quick_commands_message();
                                    let _ = host::post_tab_message(WEB_TAB_ID, &message.key, &payload);
                                    append_panel_log(&format!("quick reorder failed: {error}"));
                                    return Err(error);
                                }
                                push_quick_commands(ctx);
                            }
                            // 拖动浮层本身：记住位置，下次打开终端停在同一处。
                            Some("quick-position") => {
                                save_quick_position(QuickPosition {
                                    left: value["left"].as_f64().unwrap_or_default(),
                                    top: value["top"].as_f64().unwrap_or_default(),
                                })?;
                            }
                            // 粘贴文件：复制文件时浏览器拿不到真实路径，由插件问系统剪贴板。
                            Some("paste-files") => {
                                let paths = clipboard_file_paths();
                                let reply = json!({ "op": "file-paths", "paths": paths });
                                let _ = host::post_tab_message(
                                    WEB_TAB_ID,
                                    &message.key,
                                    &reply.to_string(),
                                );
                            }
                            // 终端页面打开时恢复这个会话之前发过的命令。
                            Some("history-load") => {
                                let reply = json!({
                                    "op": "history-data",
                                    "entries": load_history(&message.key),
                                });
                                let _ = host::post_tab_message(
                                    WEB_TAB_ID,
                                    &message.key,
                                    &reply.to_string(),
                                );
                            }
                            // 新页面单独报告提交，只有旧页面仍通过追加历史恢复运行。
                            Some("history-append") => {
                                if let Some(text) = value["text"].as_str() {
                                    append_history(&message.key, text)?;
                                }
                                if value["managed"] != true && mark_session_task_running(ctx, &message.key) {
                                    push_sessions(ctx);
                                }
                            }
                            // 终端里出现任务完成标识（如 Completed in 13min18s）：通知用户。
                            Some("task-done") => {
                                self.notify_done += 1;
                                notify_task_done(&message.key, &value, ctx);
                                flush_panel_debug_log();
                            }
                            // 智能体停下来等待用户确认/输入：通知用户回来操作。
                            Some("needs-action") => {
                                self.notify_action += 1;
                                notify_needs_action(&message.key, &value, ctx);
                                flush_panel_debug_log();
                            }
                            // 粘贴图片：落盘后把路径回给终端页面，由它输入到 PTY。
                            Some("paste-image") => {
                                let mime = value["mime"].as_str().unwrap_or("image/png");
                                let data = value["data"].as_str().unwrap_or_default();
                                let reply = match save_pasted_image(mime, data) {
                                    Ok(path) => json!({ "op": "image-path", "path": path }),
                                    Err(error) => {
                                        json!({ "op": "image-error", "message": error.to_string() })
                                    }
                                };
                                let _ = host::post_tab_message(
                                    WEB_TAB_ID,
                                    &message.key,
                                    &reply.to_string(),
                                );
                            }
                            // 粘贴文本过大：落盘为临时文本文件，把路径回给终端页面输入到 PTY。
                            Some("paste-text") => {
                                let text = value["data"].as_str().unwrap_or_default();
                                let reply = match save_pasted_text(&message.key, text, ctx) {
                                    Ok(path) => json!({ "op": "text-path", "path": path }),
                                    Err(error) => {
                                        json!({ "op": "text-error", "message": error.to_string() })
                                    }
                                };
                                let _ = host::post_tab_message(
                                    WEB_TAB_ID,
                                    &message.key,
                                    &reply.to_string(),
                                );
                            }
                            // 用户回车提交指令后，删除之前落盘的粘贴文本临时文件。
                            Some("paste-cleanup") => {
                                if let Some(paths) = value["paths"].as_array() {
                                    cleanup_pasted_texts(ctx, paths);
                                }
                            }
                            _ => {}
                        }
                    }
                }
                Ok(())
            }
            DIALOG => match event {
                ViewEvent::Message(text) => self.dialog_message(&text, ctx),
                _ => Ok(()),
            },
            PICKER => match event {
                ViewEvent::Message(text) => self.picker_message(&text, ctx),
                _ => Ok(()),
            },
            RECENT => match event {
                ViewEvent::Message(text) => self.recent_message(&text, ctx),
                _ => Ok(()),
            },
            _ => Err(Error::NotFound(view.into())),
        }
    }
}

impl AgentPanel {
    /// 安排一次延迟聚焦：宿主需要先完成对话框关闭、标签激活和 iframe 挂载，
    /// 立即发 focus 往往会落在外层编辑器容器上。
    fn schedule_terminal_focus(&mut self, key: &str) {
        self.pending_focus_key = Some(key.to_owned());
        let _ = host::schedule(FOCUS_TIMER, 250);
    }

    /// 定时器触发后用同一个 Web Tab key 重新打开/聚焦终端。
    /// open_web_tab 的 focus=true 会走编辑器原生激活路径，比 iframe 内自行 focus 可靠。
    fn refocus_pending_terminal(&mut self, ctx: &Invocation) {
        let Some(key) = self.pending_focus_key.take() else {
            return;
        };
        let Some(session) = load_sessions(ctx)
            .into_iter()
            .find(|session| session.key == key)
        else {
            return;
        };
        let args = parse_args(&session.args);
        let agents = load_agents();
        let icon = effective_session_icon(&session, &agents);
        let notify_pattern = notify_pattern_for_session(&session, &agents);
        let action_pattern = action_pattern_for_session(&session, &agents);
        if open_agent_terminal(
            &session.key,
            &session_tab_title(&session),
            &session.command,
            &args,
            &icon,
            &notify_pattern,
            &action_pattern,
        )
        .is_ok()
        {
            let _ = host::post_tab_message(WEB_TAB_ID, &session.key, r#"{"op":"focus"}"#);
        }
    }

    /// 检查运行中的 Web Tab：页面在超时前没有回应，说明系统可能只留下了会话记录，
    /// 终端页面/PTY 已经被系统关掉；按“已停止会话”的恢复路径重开并恢复原智能体会话。
    fn recover_unresponsive_terminal(&mut self, ctx: &Invocation) {
        let Some(key) = self.pending_probe_key.take() else {
            return;
        };
        let mut sessions = load_sessions(ctx);
        let Some(index) = sessions.iter().position(|session| session.key == key) else {
            return;
        };
        if !sessions[index].running {
            return;
        }
        // 先标成已停止，再复用 focus_session 的恢复逻辑：有 sid 时会带 --resume / resume。
        sessions[index].running = false;
        let id = sessions[index].id.clone();
        if save_sessions(ctx, &sessions).is_err() {
            return;
        }
        let _ = host::close_web_tab(WEB_TAB_ID, &key);
        let _ = self.focus_session(&id, ctx);
    }

    /// 页面首次挂载时返回这个 key 对应会话的规范启动参数。
    /// 跨窗口迁移可能重建 iframe；此时不能直接使用旧页面缓存的普通启动参数，
    /// 否则原 PTY 被宿主卸载后会再次新建一条智能体会话。
    fn bootstrap_terminal(
        &mut self,
        key: &str,
        fallback_program: &str,
        fallback_args: Vec<String>,
        ctx: &Invocation,
    ) {
        let mut program = fallback_program.trim().to_owned();
        let mut args = fallback_args;
        let mut sessions = load_sessions(ctx);
        if let Some(index) = sessions.iter().position(|session| session.key == key) {
            let session = &sessions[index];
            if !session.command.trim().is_empty() {
                program = session.command.trim().to_owned();
                args = parse_args(&session.args);
            }
            if let Some(profile) = profile_for(&program) {
                let mut sid = session.sid.clone();
                if sid.is_empty() && session.running {
                    if let Some(root) = project_root(ctx) {
                        let claimed = claimed_sids(&sessions, Some(index));
                        if let Some(resolved) =
                            resolve_sid(profile.id_command, &root, &claimed, session.created_ms)
                        {
                            sid = resolved;
                            sessions[index].sid = sid.clone();
                            let _ = save_sessions(ctx, &sessions);
                        }
                    }
                }
                if !sid.is_empty() {
                    args = with_id(profile.resume_args, &sid);
                }
            }
        }
        let configured_agents = load_agents();
        let session = sessions
            .iter()
            .find(|session| session.key == key);
        let notify_pattern = session
            .map(|session| notify_pattern_for_session(session, &configured_agents))
            .unwrap_or_default();
        let action_pattern = session
            .map(|session| action_pattern_for_session(session, &configured_agents))
            .unwrap_or_default();
        let label_token = session
            .map(|session| short_id(&session.id))
            .unwrap_or_else(|| label_token_for_key(key));
        let reply = json!({
            "op": "terminal-launch",
            "program": program,
            "args": args,
            "broker_id": broker_session_name(key),
            "broker_script": broker_script_file().unwrap_or_default(),
            "label_token": label_token,
            "notify_pattern": notify_pattern,
            "action_pattern": action_pattern,
            "scrollback": load_scrollback(),
            "diagnostic_log": diagnostic_log_enabled(),
        });
        let _ = host::post_tab_message(WEB_TAB_ID, key, &reply.to_string());
    }

    /// + 号：打开带图标的智能体选择对话框。
    fn pick_agent(&mut self, _ctx: &Invocation) -> Result<(), Error> {
        let agents = load_agents();
        if agents.is_empty() {
            host::notify(
                NotificationLevel::Info,
                "antlord-agents",
                "还没有配置智能体。先添加名称、命令和参数，例如 claude 和 --dangerously-skip-permissions。",
            );
            return host::reveal_view(DIALOG);
        }
        host::reveal_view(PICKER)?;
        push_picker_agents(&agents)
    }

    /// 处理选择对话框的加载和选择消息。只接受当前配置中的智能体 id。
    fn picker_message(&mut self, text: &str, ctx: &Invocation) -> Result<(), Error> {
        let Ok(message) = serde_json::from_str::<Value>(text) else {
            return Ok(());
        };
        match message.get("op").and_then(Value::as_str) {
            Some("load") => push_picker_agents(&load_agents()),
            Some("select") => {
                let Some(id) = message.get("id").and_then(Value::as_str) else {
                    return Ok(());
                };
                let Some(agent) = load_agents().into_iter().find(|agent| agent.id == id) else {
                    return Ok(());
                };
                self.launch(&agent, ctx)
            }
            _ => Ok(()),
        }
    }

    /// 打开「最近会话」对话框：先显示窗口，再推一次按最近使用时间排序的会话。
    fn open_recent(&mut self, ctx: &Invocation) -> Result<(), Error> {
        host::reveal_view(RECENT)?;
        push_recent_sessions(ctx)
    }

    /// 最近会话对话框发来的加载和选择消息；选中的会话沿用面板的定位/恢复逻辑。
    fn recent_message(&mut self, text: &str, ctx: &Invocation) -> Result<(), Error> {
        let Ok(message) = serde_json::from_str::<Value>(text) else {
            return Ok(());
        };
        match message.get("op").and_then(Value::as_str) {
            Some("load") => push_recent_sessions(ctx),
            Some("select") => {
                let Some(id) = message.get("id").and_then(Value::as_str) else {
                    return Ok(());
                };
                self.focus_session(id, ctx)
            }
            _ => Ok(()),
        }
    }

    /// 开一个终端并立即启动该智能体，然后在面板里加一条会话。
    fn launch(&mut self, agent: &Agent, ctx: &Invocation) -> Result<(), Error> {
        if ctx.project().is_none() {
            return Err("请先打开一个项目，再启动antlord-agents。".into());
        }
        // 会话 id 由智能体分配，插件事后按「id 命令」去它的存储里取。
        let args = parse_args(&agent.args);
        let id = new_id();
        let key = format!("agent-{id}");
        // 新会话可能因插件重载复用同一个短 key，不能继承旧会话的通知去重记录。
        clear_completions(&key);
        let op = open_agent_terminal(
            &key,
            NEW_TITLE,
            &agent.command,
            &args,
            &agent.icon,
            &agent.notify_pattern,
            &agent.action_pattern,
        )?;
        // 页面刚创建时还没监听消息，这里先发一次；页面 boot 时也会自己聚焦。
        let _ = host::post_tab_message(WEB_TAB_ID, &key, r#"{"op":"focus"}"#);
        self.schedule_terminal_focus(&key);

        let mut sessions = load_sessions(ctx);
        let created_ms = now_ms();
        sessions.push(Session {
            id,
            project_root: project_root(ctx).unwrap_or_default(),
            title: NEW_TITLE.to_owned(),
            agent: agent.name.clone(),
            icon: agent.icon.clone(),
            command: agent.command.clone(),
            args: agent.args.clone(),
            created_ms,
            used_ms: created_ms,
            running: true,
            task_done: false,
            needs_action: false,
            key: key.clone(),
            op,
            sid: String::new(),
        });
        save_sessions(ctx, &sessions)?;
        push_sessions(ctx);
        self.schedule_watch(ctx, true);
        Ok(())
    }

    /// 按会话 key 或 id 聚焦它的终端：通知按钮和右下角提示点击时调用。
    fn focus_terminal_reference(&mut self, reference: &str, ctx: &Invocation) {
        let sessions = load_sessions(ctx);
        let Some(session) = sessions
            .iter()
            .find(|session| session.key == reference || session.id == reference)
            .cloned()
        else {
            return;
        };
        let result = self.focus_session(&session.id, ctx);
        let select = json!({ "op": "select-session", "id": session.id });
        let _ = host::post_view_message(VIEW, &select.to_string());
        let _ = result;
    }

    /// 点会话：定位到它的终端。同一个键重新打开会聚焦正在运行的终端；
    /// 已经退出的终端会按原来的命令重新启动。
    fn focus_session(&mut self, id: &str, ctx: &Invocation) -> Result<(), Error> {
        let mut sessions = load_sessions(ctx);
        let Some(index) = sessions.iter().position(|session| session.id == id) else {
            return Ok(());
        };
        let used_ms = now_ms();
        let used_changed = sessions[index].used_ms != used_ms;
        sessions[index].used_ms = used_ms;
        let session = sessions[index].clone();
        let tab = session_tab_title(&session);
        // 每次点击都先尝试绑定智能体自己的会话 id。若标签仍在，open_web_tab
        // 只会聚焦它，不会重载页面；若标签已被关闭，则新页面会用 --resume
        // 启动，从而同时覆盖“关闭事件丢失”和“已停止会话”两种情况。
        let mut fresh_start = false;
        let mut sid_changed = false;
        let args = if let Some(profile) = profile_for(&session.command) {
            if sessions[index].sid.is_empty()
                && let Some(root) = project_root(ctx)
            {
                let claimed = claimed_sids(&sessions, Some(index));
                if let Some(sid) = resolve_sid(
                    profile.id_command,
                    &root,
                    &claimed,
                    sessions[index].created_ms,
                ) {
                    sessions[index].sid = sid;
                    sid_changed = true;
                }
            }
            if !sessions[index].sid.is_empty() {
                with_id(profile.resume_args, &sessions[index].sid)
            } else if session.running {
                parse_args(&session.args)
            } else {
                let question = format!(
                    "找不到「{} · {}」的会话 id，无法恢复历史对话。\n是否重新开启一个新的会话？",
                    session.title, session.agent
                );
                if !host::confirm("无法恢复历史对话", &question)? {
                    return Ok(());
                }
                fresh_start = true;
                sessions[index].sid.clear();
                parse_args(&session.args)
            }
        } else {
            parse_args(&session.args)
        };
        // 同一个 key 重新打开：宿主会聚焦已有终端；终端已退出才会新起一个。
        let configured_agents = load_agents();
        let icon = effective_session_icon(&session, &configured_agents);
        let notify_pattern = notify_pattern_for_session(&session, &configured_agents);
        let action_pattern = action_pattern_for_session(&session, &configured_agents);
        let op = open_agent_terminal(
            &session.key,
            &tab,
            &session.command,
            &args,
            &icon,
            &notify_pattern,
            &action_pattern,
        )?;
        // 标签已存在时宿主只会聚焦它，这里让终端页面把键盘焦点交给终端。
        let _ = host::post_tab_message(WEB_TAB_ID, &session.key, r#"{"op":"focus"}"#);
        self.schedule_terminal_focus(&session.key);
        if session.running {
            // 运行中的会话只探活，不改变启动参数；只有收不到 pong 才会进入恢复流程。
            self.pending_probe_key = Some(session.key.clone());
            let _ = host::schedule(PROBE_TIMER, PROBE_DELAY_MS);
            let _ = host::post_tab_message(WEB_TAB_ID, &session.key, r#"{"op":"terminal-ping"}"#);
        }
        let lifecycle_changed = !session.running || session.op != op || fresh_start;
        if !session.running || session.op != op || fresh_start || sid_changed || used_changed {
            if !session.running || session.op != op || fresh_start || sid_changed {
                sessions[index].task_done = false;
                sessions[index].needs_action = false;
            }
            sessions[index].running = true;
            sessions[index].op = op;
            save_sessions(ctx, &sessions)?;
            push_sessions(ctx);
        }
        // 仅更新最近使用时间时保留调度档位；SID 变化只重算工作，不推迟已有更早期限。
        if lifecycle_changed || sid_changed {
            let root = project_root(ctx);
            let timer_id = watch_timer_id(root.as_deref());
            self.schedule_watch_for(&timer_id, &sessions, lifecycle_changed);
        }
        Ok(())
    }

    /// 按 Web Tab 的 key 找到会话并改名。用户是在终端里敲的 `/rename 新标题`，
    /// 所以只同步窗口标题和会话列表，不再把 `/rename` 反向输入给终端（避免重复执行）。
    fn rename_by_key(&mut self, key: &str, title: &str, ctx: &Invocation) -> Result<(), Error> {
        let sessions = load_sessions(ctx);
        let Some(session) = sessions.iter().find(|session| session.key == key) else {
            return Ok(());
        };
        let id = session.id.clone();
        self.rename_session(&id, title, ctx, false)
    }

    /// 改标题：存下来；`notify_agent` 为真时再在运行中的终端里执行 `/rename 新标题`。
    fn rename_session(
        &mut self,
        id: &str,
        title: &str,
        ctx: &Invocation,
        notify_agent: bool,
    ) -> Result<(), Error> {
        let Some(title) = clean_title(title) else {
            return Ok(());
        };
        let mut sessions = load_sessions(ctx);
        let Some(index) = sessions.iter().position(|session| session.id == id) else {
            return Ok(());
        };
        if sessions[index].title == title {
            return Ok(());
        }
        sessions[index].title = title.clone();
        let now = now_ms();
        self.recent_renames
            .retain(|_, (_, until)| *until > now);
        self.recent_renames.insert(
            sessions[index].key.clone(),
            (title.clone(), now.saturating_add(RENAME_GRACE_MS)),
        );
        let tab_title = session_tab_title(&sessions[index]);
        let _ = host::update_web_tab(
            WEB_TAB_ID,
            &sessions[index].key,
            &WebTabPatch {
                title: Some(tab_title.clone()),
                ..Default::default()
            },
        );
        // 同步终端页顶部显示的标题。
        let _ = host::post_tab_message(
            WEB_TAB_ID,
            &sessions[index].key,
            &json!({ "op": "title", "title": tab_title }).to_string(),
        );
        save_sessions(ctx, &sessions)?;
        if notify_agent && sessions[index].running {
            // Web Tab 页面转发到它唯一拥有的 PTY。
            let message =
                json!({ "op": "input", "data": format!("/rename {title}\r") }).to_string();
            let _ = host::post_tab_message(WEB_TAB_ID, &sessions[index].key, &message);
        }
        push_sessions(ctx);
        Ok(())
    }

    /// 关闭对应的 Web Tab。每个标签页拥有自己的 PTY，宿主会在关闭标签时立即销毁它；
    /// 即使会话状态已经是「已停止」，也要关掉可能仍然开着的窗口，避免终端页面留在后台占用内存。
    fn queue_terminal_closes(&mut self, sessions: &[Session]) {
        for session in sessions {
            // 透明代理会话在主 PTY 销毁后仍会保留智能体，真正删除/关闭会话时必须显式退出。
            self.cancel_broker_quit(&session.key);
            self.page_instances.remove(&session.key);
            self.recent_renames.remove(&session.key);
            quit_broker_session(&session.key);
            // 先让终端页面主动 pty-kill 结束进程，再关闭 Web Tab 释放页面内存。
            let _ = host::post_tab_message(WEB_TAB_ID, &session.key, r#"{"op":"shutdown"}"#);
            let _ = host::close_web_tab(WEB_TAB_ID, &session.key);
        }
        flush_panel_debug_log();
    }

    /// 宿主确认 Web Tab 被关闭：标记会话停止，并延迟清理透明代理会话。
    fn note_tab_closed(&mut self, key: &str, ctx: &Invocation) -> bool {
        self.schedule_broker_quit(key);
        cleanup_session_pasted_texts(ctx, key);
        flush_panel_debug_log();
        mark_session_stopped(ctx, key)
    }

    /// 记录某个会话的终端页面实例与存活状态；另一个窗口/分屏里的页面附着时也会更新它。
    fn broker_seen(&mut self, key: &str, instance: Option<&str>, ctx: &Invocation) {
        if let Some(instance) = instance.map(str::trim).filter(|value| !value.is_empty()) {
            self.page_instances
                .insert(key.to_owned(), instance.to_owned());
        }
        let _ = mark_session_running(ctx, key);
    }

    /// 启动握手来自新页面（实例不同或旧页面无实例标识）时，说明已有页面重新接管。
    fn cancel_broker_quit_on_bootstrap(&mut self, key: &str, instance: Option<&str>) {
        let Some(instance) = instance.map(str::trim).filter(|value| !value.is_empty()) else {
            self.cancel_broker_quit(key);
            return;
        };
        let reattached = self
            .pending_broker_quits
            .iter()
            .any(|item| item.key == key && item.known_instance.as_deref() != Some(instance));
        if reattached {
            self.cancel_broker_quit(key);
        }
    }

    /// 只有对本次清理探活请求的有效回应才取消清理。
    fn confirm_broker_alive(&mut self, key: &str, probe: &str) -> bool {
        let mut matched = false;
        self.pending_broker_quits.retain(|item| {
            let hit = item.key == key && item.probe_id.as_deref() == Some(probe);
            matched |= hit;
            !hit
        });
        if matched {
            self.reschedule_broker_timer();
        }
        matched
    }

    fn cancel_broker_quit(&mut self, key: &str) {
        self.pending_broker_quits
            .retain(|item| item.key != key);
        self.reschedule_broker_timer();
    }

    fn reschedule_broker_timer(&self) {
        if let Some(next) = self
            .pending_broker_quits
            .iter()
            .map(|item| item.next_check_ms)
            .min()
        {
            let delay = next
                .saturating_sub(now_ms())
                .clamp(250, 86_400_000) as u32;
            let _ = host::schedule(BROKER_QUIT_TIMER, delay);
        } else {
            let _ = host::cancel_schedule(BROKER_QUIT_TIMER);
        }
    }

    fn schedule_broker_quit(&mut self, key: &str) {
        let now = now_ms();
        let known_instance = self.page_instances.get(key).cloned();
        self.pending_broker_quits
            .retain(|item| item.key != key);
        self.pending_broker_quits.push(BrokerQuit {
            key: key.to_owned(),
            known_instance,
            next_check_ms: now.saturating_add(u64::from(BROKER_QUIT_DELAY_MS)),
            probe_id: None,
            attempts: 0,
        });
        self.reschedule_broker_timer();
    }

    /// 宽限期到期后向同 key 页面发送带唯一标识的探活；无回应时做有界复核，仍无人接管才结束代理。
    fn flush_broker_quits(&mut self) {
        let now = now_ms();
        let earliest = self
            .pending_broker_quits
            .iter()
            .map(|item| item.next_check_ms)
            .min()
            .unwrap_or(0);
        let mut kept = Vec::new();
        for mut item in std::mem::take(&mut self.pending_broker_quits) {
            if now < item.next_check_ms && item.next_check_ms != earliest {
                kept.push(item);
                continue;
            }
            let has_page = self.page_instances.contains_key(&item.key) || item.known_instance.is_some();
            if !has_page {
                self.page_instances.remove(&item.key);
                quit_broker_session(&item.key);
                continue;
            }
            if item.attempts < BROKER_MAX_PROBES {
                let probe = format!("probe-{}", new_id());
                let message = json!({ "op": "terminal-ping", "probe": probe }).to_string();
                if host::post_tab_message(WEB_TAB_ID, &item.key, &message).is_err() {
                    append_panel_debug(&format!(
                        "broker probe delivery failed key={} attempt={}",
                        item.key,
                        item.attempts + 1
                    ));
                }
                item.probe_id = Some(probe);
                item.attempts += 1;
                item.next_check_ms = now.saturating_add(u64::from(BROKER_RECHECK_MS));
                kept.push(item);
            } else {
                self.page_instances.remove(&item.key);
                quit_broker_session(&item.key);
            }
        }
        self.pending_broker_quits = kept;
        self.reschedule_broker_timer();
    }

    /// 批量关闭选中的会话：确认一次，逐个终止终端并删除记录。
    fn remove_sessions(&mut self, ids: &[String], ctx: &Invocation) -> Result<(), Error> {
        let sessions = load_sessions(ctx);
        let targets: Vec<Session> = sessions
            .iter()
            .filter(|session| ids.iter().any(|id| id == &session.id))
            .cloned()
            .collect();
        if targets.is_empty() {
            return Ok(());
        }
        let running = targets.iter().filter(|session| session.running).count();
        let question = if running > 0 {
            format!(
                "关闭选中的 {} 个会话并删除？\n其中 {} 个正在运行，会先终止并关闭它们的终端。",
                targets.len(),
                running
            )
        } else {
            format!("关闭选中的 {} 个会话并删除？", targets.len())
        };
        if !host::confirm("关闭选中的会话", &question)? {
            return Ok(());
        }
        self.queue_terminal_closes(&targets);
        for session in &targets {
            clear_history(&session.key);
            clear_completions(&session.key);
        }
        let kept: Vec<Session> = sessions
            .into_iter()
            .filter(|session| !ids.iter().any(|id| id == &session.id))
            .collect();
        save_sessions(ctx, &kept)?;
        push_sessions(ctx);
        self.schedule_watch(ctx, true);
        Ok(())
    }

    /// 清空当前项目的全部会话：确认一次，终止仍在运行的终端并删除所有记录。
    fn clear_sessions(&mut self, ctx: &Invocation) -> Result<(), Error> {
        let sessions = load_sessions(ctx);
        if sessions.is_empty() {
            return Ok(());
        }
        let running = sessions.iter().filter(|session| session.running).count();
        let question = if running > 0 {
            format!(
                "清空当前项目的全部 {} 个会话？\n其中 {} 个正在运行，会先终止并关闭它们的终端。",
                sessions.len(),
                running
            )
        } else {
            format!("清空当前项目的全部 {} 个会话？", sessions.len())
        };
        if !host::confirm("清空所有会话", &question)? {
            return Ok(());
        }
        self.queue_terminal_closes(&sessions);
        for session in &sessions {
            clear_history(&session.key);
            clear_completions(&session.key);
        }
        save_sessions(ctx, &[])?;
        push_sessions(ctx);
        self.schedule_watch(ctx, true);
        Ok(())
    }

    /// 关闭一条会话：先问一次，确认后删记录，并把它的终端终止、标签关掉。
    fn remove_session(&mut self, id: &str, ctx: &Invocation) -> Result<(), Error> {
        let mut sessions = load_sessions(ctx);
        let Some(index) = sessions.iter().position(|session| session.id == id) else {
            return Ok(());
        };
        let session = sessions[index].clone();
        let question = if session.running {
            format!(
                "关闭「{} · {}」并删除这条会话？\n确认后会终止它正在运行的终端，并关闭终端标签页。",
                session.title, session.agent
            )
        } else {
            format!(
                "关闭「{} · {}」并删除这条会话？\n它的终端已经停止，会关闭仍可能开着的终端标签页并删除列表记录。",
                session.title, session.agent
            )
        };
        if !host::confirm("关闭会话", &question)? {
            return Ok(());
        }

        // 无论运行中还是已停止，都关闭对应的 Web Tab：已停止的会话也可能留着页面在后台。
        self.queue_terminal_closes(std::slice::from_ref(&session));
        clear_history(&session.key);
        clear_completions(&session.key);
        sessions.remove(index);
        save_sessions(ctx, &sessions)?;
        push_sessions(ctx);
        self.schedule_watch(ctx, true);
        Ok(())
    }

    /// 面板页发来的消息：激活会话、移除会话、新建、打开配置。
    fn panel_message(&mut self, text: &str, ctx: &Invocation) -> Result<(), Error> {
        let Ok(message) = serde_json::from_str::<Value>(text) else {
            return Ok(());
        };
        let id = message["id"].as_str().unwrap_or_default();
        match message["op"].as_str().unwrap_or_default() {
            "activate" => self.focus_session(id, ctx),
            "remove" => self.remove_session(id, ctx),
            "removeMany" => {
                let ids: Vec<String> = message["ids"]
                    .as_array()
                    .map(|list| {
                        list.iter()
                            .filter_map(|value| value.as_str().map(str::to_owned))
                            .collect::<Vec<_>>()
                    })
                    .unwrap_or_default();
                self.remove_sessions(&ids, ctx)
            }
            "clearAll" => self.clear_sessions(ctx),
            "rename" => {
                let title = message["title"].as_str().unwrap_or_default();
                self.rename_session(id, title, ctx, true)
            }
            "sync" => {
                // 兼容旧面板页面的周期性 sync 请求：只确保调度已存在，不在这里执行 Shell。
                self.schedule_watch(ctx, false);
                Ok(())
            }
            "new" => self.pick_agent(ctx),
            "configure" => host::reveal_view(DIALOG),
            _ => Ok(()),
        }
    }

    /// 配置对话框：两个标签页（智能体 / 快捷指令）共用一次保存。
    fn dialog_message(&mut self, text: &str, ctx: &Invocation) -> Result<(), Error> {
        let Ok(message) = serde_json::from_str::<Value>(text) else {
            return Ok(());
        };
        match message["op"].as_str().unwrap_or_default() {
            "load" => post_dialog_state(""),
            "clear-logs" => match clear_panel_logs() {
                Ok(()) => host::post_view_message(
                    DIALOG,
                    &json!({ "op": "notice", "status": "日志已清除", "tone": "ok" }).to_string(),
                ),
                Err(error) => post_dialog_error(&format!("清除日志失败：{error}")),
            },
            "list-processes" => match list_agent_processes() {
                Some(mut items) => {
                    let infos = session_info_by_token();
                    for item in &mut items {
                        let name = item["name"].as_str().unwrap_or_default().to_owned();
                        let mut token = name.strip_prefix("openidea-agents-").unwrap_or_default();
                        // 短号冲突时的 -2、-3 后缀去掉后再查会话信息。
                        if !infos.contains_key(token) {
                            if let Some((base, suffix)) = token.rsplit_once('-') {
                                if !base.is_empty() && suffix.chars().all(|c| c.is_ascii_digit()) {
                                    token = base;
                                }
                            }
                        }
                        if let Some((project, agent)) = infos.get(token) {
                            item["project"] = json!(project);
                            item["agent"] = json!(agent);
                        }
                    }
                    host::post_view_message(
                        DIALOG,
                        &json!({ "op": "processes", "items": items }).to_string(),
                    )
                }
                None => post_dialog_error("读取进程列表失败：需要授权一个本机 shell（zsh / bash / sh）。"),
            },
            "stop-process" => {
                let pid = message["pid"]
                    .as_str()
                    .map(str::to_owned)
                    .or_else(|| message["pid"].as_u64().map(|value| value.to_string()))
                    .unwrap_or_default();
                let pid = pid.trim();
                let Some(items) = list_agent_processes() else {
                    return post_dialog_error("停止进程失败：需要授权一个本机 shell（zsh / bash / sh）。");
                };
                // 只停止刚刚从 ps 里读到的进程，避免误杀同名的其他进程。
                let Some(target) = items
                    .into_iter()
                    .find(|item| item["pid"].as_str() == Some(pid))
                else {
                    return post_dialog_error("进程不存在或不是 openidea-agents 进程，请刷新后重试。");
                };
                let name = target["name"].as_str().unwrap_or("openidea-agents");
                if !host::confirm(
                    "停止进程",
                    &format!("确定要停止 {name}（PID {pid}）吗？\n终端里未保存的内容会丢失。"),
                )? {
                    return host::post_view_message(
                        DIALOG,
                        &json!({ "op": "notice", "status": "已取消停止进程。", "tone": "ok" }).to_string(),
                    );
                }
                if run_shell(&format!("kill -9 {}", shell_quote(pid))).is_none() {
                    return post_dialog_error("停止进程失败：需要授权一个本机 shell（zsh / bash / sh）。");
                }
                host::post_view_message(
                    DIALOG,
                    &json!({
                        "op": "process-stopped",
                        "status": format!("已停止 {name}（PID {pid}）。")
                    })
                    .to_string(),
                )
            }
            "stop-all-processes" => {
                let Some(items) = list_agent_processes() else {
                    return post_dialog_error("读取进程列表失败：需要授权一个本机 shell（zsh / bash / sh）。");
                };
                if items.is_empty() {
                    return host::post_view_message(
                        DIALOG,
                        &json!({ "op": "notice", "status": "没有需要停止的进程。", "tone": "ok" }).to_string(),
                    );
                }
                let detail: Vec<String> = items
                    .iter()
                    .map(|item| {
                        format!(
                            "{}（PID {}）",
                            item["name"].as_str().unwrap_or("openidea-agents"),
                            item["pid"].as_str().unwrap_or_default()
                        )
                    })
                    .collect();
                let question = format!(
                    "确定要停止全部 {} 个智能体进程吗？\n{}\n终端里未保存的内容会丢失。",
                    items.len(),
                    detail.join("\n")
                );
                if !host::confirm("停止全部进程", &question)? {
                    return host::post_view_message(
                        DIALOG,
                        &json!({ "op": "notice", "status": "已取消停止全部进程。", "tone": "ok" }).to_string(),
                    );
                }
                // PID 全部来自刚刚核对过的列表，逐个 kill，不引入列表外的进程。
                let mut command = String::new();
                for item in &items {
                    let pid = item["pid"].as_str().unwrap_or_default().trim();
                    if pid.is_empty() {
                        continue;
                    }
                    command.push_str(&format!("kill -9 {} 2>/dev/null; ", shell_quote(pid)));
                }
                if command.is_empty() || run_shell(&command).is_none() {
                    return post_dialog_error("停止进程失败：需要授权一个本机 shell（zsh / bash / sh）。");
                }
                let remaining = list_agent_processes().unwrap_or_default().len();
                let stopped = items.len().saturating_sub(remaining);
                let status = if remaining == 0 {
                    format!("已停止全部 {stopped} 个进程。")
                } else {
                    format!("已停止 {stopped} 个进程，仍有 {remaining} 个在运行。")
                };
                host::post_view_message(
                    DIALOG,
                    &json!({ "op": "process-stopped", "status": status }).to_string(),
                )
            }
            "list-pasted-files" => post_pasted_files(ctx, ""),
            "delete-pasted-file" => {
                let path = message["path"].as_str().unwrap_or_default().trim().to_owned();
                if !pasted_text_path_valid(ctx, &path) {
                    return post_dialog_error("无效的临时文件路径。");
                }
                if !remove_pasted_text_paths(ctx, &[path]) {
                    return post_dialog_error("删除临时文件失败：需要授权一个本机 shell（zsh / bash / sh）。");
                }
                post_pasted_files(ctx, "已删除临时文件。")
            }
            "clear-pasted-files" => {
                let files = pasted_text_files(ctx);
                if files.is_empty() {
                    return post_pasted_files(ctx, "没有需要清理的临时文件。");
                }
                if !host::confirm(
                    "清理临时文件",
                    &format!("确定要清理全部 {} 个临时文件吗？", files.len()),
                )? {
                    return host::post_view_message(
                        DIALOG,
                        &json!({ "op": "notice", "status": "已取消清理临时文件。", "tone": "ok" }).to_string(),
                    );
                }
                let count = files.len();
                let paths: Vec<String> = files.into_iter().map(|(path, _, _, _)| path).collect();
                if !remove_pasted_text_paths(ctx, &paths) {
                    return post_dialog_error("清理临时文件失败：需要授权一个本机 shell（zsh / bash / sh）。");
                }
                post_pasted_files(ctx, &format!("已清理全部 {count} 个临时文件。"))
            }
            "save" => {
                let Some(list) = message["agents"].as_array() else {
                    return post_dialog_state("");
                };
                let previous_agents = load_agents();
                let mut agents: Vec<Agent> = Vec::new();
                for (index, item) in list.iter().enumerate() {
                    let name = item["name"].as_str().unwrap_or_default().trim();
                    let command = item["command"].as_str().unwrap_or_default().trim();
                    let args = item["args"].as_str().unwrap_or_default().trim();
                    let icon = item["icon"].as_str().unwrap_or_default().trim();
                    let notify_pattern = item["notify_pattern"].as_str().unwrap_or_default().trim();
                    let action_pattern = item["action_pattern"].as_str().unwrap_or_default().trim();

                    if name.is_empty() && command.is_empty() {
                        continue;
                    }
                    if name.is_empty() {
                        return post_dialog_error(&format!("第 {} 个智能体缺少名称。", index + 1));
                    }
                    if command.is_empty() {
                        return post_dialog_error(&format!("智能体「{name}」缺少命令。"));
                    }
                    if !icon.is_empty() && !is_valid_icon_value(icon) {
                        return post_dialog_error(&format!(
                            "智能体「{name}」的图标必须是相对 .svg 路径或上传的 PNG 图标。"
                        ));
                    }
                    if notify_pattern.chars().count() > 2000
                        || notify_pattern.chars().any(|ch| matches!(ch, '\0'))
                        || notify_pattern
                            .lines()
                            .any(|line| line.trim().chars().count() > 200)
                    {
                        return post_dialog_error(&format!(
                            "智能体「{name}」的触发消息通知关键字每行不能超过 200 个字符，总共不能超过 2000 个字符。"
                        ));
                    }
                    if action_pattern.chars().count() > 2000
                        || action_pattern.chars().any(|ch| matches!(ch, '\0'))
                        || action_pattern
                            .lines()
                            .any(|line| line.trim().chars().count() > 200)
                    {
                        return post_dialog_error(&format!(
                            "智能体「{name}」的需要用户操作关键字每行不能超过 200 个字符，总共不能超过 2000 个字符。"
                        ));
                    }
                    if agents.iter().any(|agent| agent.name == name) {
                        return post_dialog_error(&format!("智能体名称「{name}」重复了。"));
                    }
                    let existing = item["id"].as_str().unwrap_or_default().trim();
                    let id = if existing.is_empty() {
                        new_id()
                    } else {
                        existing.to_owned()
                    };
                    agents.push(Agent {
                        id,
                        name: name.to_owned(),
                        command: command.to_owned(),
                        args: args.to_owned(),
                        icon: icon.to_owned(),
                        notify_pattern: notify_pattern.to_owned(),
                        action_pattern: action_pattern.to_owned(),
                    });
                }
                // 先校验所有字段再写入：旧页面缺字段时保留原配置，非法值直接回报错误。
                let new_quick = if let Some(list) = message.get("quick").and_then(Value::as_array) {
                    match parse_quick_commands(list) {
                        Ok(quick) => Some(quick),
                        Err(error) => return post_dialog_error(&error),
                    }
                } else {
                    None
                };
                let scrollback_update = if message.get("scrollback").is_some() {
                    match parse_scrollback(&message["scrollback"]) {
                        Some(rows) => Some(rows),
                        None => return post_dialog_error("终端回滚行数只能是 1000、2000 或 5000。"),
                    }
                } else {
                    None
                };
                let diagnostic_update = if message.get("diagnostic_log").is_some() {
                    match message["diagnostic_log"].as_bool() {
                        Some(enabled) => Some(enabled),
                        None => return post_dialog_error("详细诊断日志选项必须是布尔值。"),
                    }
                } else {
                    None
                };
                let previous_quick = new_quick.as_ref().map(|_| load_quick_commands());
                if let Some(quick) = &new_quick {
                    save_quick_commands(quick)?;
                }
                if let Some(rows) = scrollback_update {
                    save_scrollback(rows)?;
                }
                if let Some(enabled) = diagnostic_update {
                    save_diagnostic_log(enabled)?;
                }
                save_agents(&agents)?;
                let quick_changed = match (&previous_quick, &new_quick) {
                    (Some(old), Some(new)) => !same_quick_commands(old, new),
                    _ => false,
                };
                let sessions = load_sessions(ctx);
                if quick_changed {
                    // 已经打开的终端页面立即换成新的快捷指令。
                    let payload = quick_commands_message();
                    for session in &sessions {
                        let _ = host::post_tab_message(WEB_TAB_ID, &session.key, &payload);
                    }
                }
                // 已经打开的终端页面只在对应关键字真的变化时更新配置。
                for session in &sessions {
                    let notify = notify_pattern_for_session(session, &agents);
                    if notify != notify_pattern_for_session(session, &previous_agents) {
                        let message = json!({ "op": "notify-pattern", "pattern": notify });
                        let _ = host::post_tab_message(WEB_TAB_ID, &session.key, &message.to_string());
                    }
                    let action = action_pattern_for_session(session, &agents);
                    if action != action_pattern_for_session(session, &previous_agents) {
                        let message = json!({ "op": "action-pattern", "pattern": action });
                        let _ = host::post_tab_message(WEB_TAB_ID, &session.key, &message.to_string());
                    }
                }
                post_dialog_state("已保存")?;
                // 面板上的智能体数量跟着变。
                host::refresh_view(VIEW);
                Ok(())
            }
            _ => Ok(()),
        }
    }
}

/// 标签关闭后延迟清理透明代理会话；期间通过探活确认是否还有活动页面持有该会话。
const BROKER_QUIT_TIMER: &str = "broker-quit";
const BROKER_QUIT_DELAY_MS: u32 = 2_000;
/// 宽限期结束后仍未收到探活回应时的有界复核间隔与次数。
const BROKER_RECHECK_MS: u32 = 500;
const BROKER_MAX_PROBES: u32 = 4;

/// 每个代理会话固定的短名，避免 Unix socket 路径过长。
fn broker_session_name(key: &str) -> String {
    format!("{BROKER_PREFIX}{:08x}", fnv1a(key.as_bytes()) as u32)
}

/// 透明代理脚本放在插件私有目录（无需额外 fs 授权）。
/// 内容不变时不再重复覆盖写，避免每次打开/聚焦标签都产生写盘。
fn broker_script_file() -> Option<String> {
    let dir = host::fs::plugin_dir().ok()?;
    let separator = if dir.contains('\\') { "\\" } else { "/" };
    let path = format!("{dir}{separator}{BROKER_SCRIPT_NAME}");
    if !matches!(host::fs::read_file(&path), Ok(body) if body == BROKER_SCRIPT) {
        host::fs::write_file(&path, BROKER_SCRIPT).ok()?;
    }
    Some(path)
}

/// 插件侧诊断日志：与 Python 代理的 broker.log 分开存放，避免两个进程互相覆盖。
/// panel.log 上限 128 KiB + broker.log 上限 128 KiB，总预算 256 KiB。
const PANEL_LOG_NAME: &str = "panel.log";
const BROKER_LOG_NAME: &str = "broker.log";
const PANEL_LOG_LIMIT: usize = 128 * 1024;
/// 详细诊断日志按条数或字节数合并写入。
const PANEL_DEBUG_BATCH_LINES: usize = 32;
const PANEL_DEBUG_BATCH_BYTES: usize = 8 * 1024;

struct PendingPanelLog {
    lines: Vec<String>,
    bytes: usize,
    dropped: u64,
}

static PENDING_PANEL_LOG: std::sync::Mutex<PendingPanelLog> = std::sync::Mutex::new(PendingPanelLog {
    lines: Vec::new(),
    bytes: 0,
    dropped: 0,
});

/// 终端页的诊断行：普通详细日志受诊断开关控制，失败类别日志默认保留。
fn handle_terminal_log(value: &Value) {
    let text = value["text"].as_str().unwrap_or_default();
    if value["debug"].as_bool().unwrap_or(false) {
        append_panel_debug(text);
    } else {
        append_panel_log(text);
    }
}

/// 写入一批日志行；超过上限时丢弃较早内容并保留丢弃计数。
fn write_panel_log_lines(lines: &[String], dropped: u64) -> bool {
    let Ok(dir) = host::fs::plugin_dir() else {
        return false;
    };
    let separator = if dir.contains('\\') { "\\" } else { "/" };
    let path = format!("{dir}{separator}{}", PANEL_LOG_NAME);
    let mut log = host::fs::read_file(&path).unwrap_or_default();
    for line in lines {
        log.push_str(line);
        log.push('\n');
    }
    if dropped > 0 {
        log.push_str(&format!("... dropped {dropped} earlier diagnostic lines\n"));
    }
    // 日志保留行数跟随终端回滚行数设置：只保留最新的 N 行，较早的行删除。
    let keep_lines = load_scrollback() as usize;
    let entries: Vec<&str> = log.lines().collect();
    if entries.len() > keep_lines {
        let skipped = entries.len() - keep_lines;
        let mut kept: Vec<String> = entries[skipped..]
            .iter()
            .map(|line| (*line).to_owned())
            .collect();
        if let Some(first) = kept.first_mut() {
            *first = format!("... dropped {skipped} earlier log lines | {first}");
        }
        log = kept.join("\n");
        log.push('\n');
    }
    if log.len() > PANEL_LOG_LIMIT {
        let mut start = log.len() - PANEL_LOG_LIMIT / 2;
        while start < log.len() && !log.is_char_boundary(start) {
            start += 1;
        }
        let skipped_lines = log[..start].matches('\n').count();
        if let Some(next) = log[start..].find('\n') {
            start += next + 1;
        }
        log = format!(
            "... dropped {skipped_lines} earlier lines\n{}",
            &log[start..]
        );
    }
    host::fs::write_file(&path, &log).is_ok()
}

/// 立即写入故障/失败日志（严重错误不合并延迟）。
fn append_panel_log(text: &str) {
    let text = text.trim();
    if text.is_empty() {
        return;
    }
    let line: String = text.chars().take(500).collect();
    let entry = format!("{} page {}", log_timestamp(), line);
    if !write_panel_log_lines(&[entry], 0) {
        if let Ok(mut pending) = PENDING_PANEL_LOG.lock() {
            pending.dropped += 1;
        }
    }
}

/// 详细诊断日志：仅在诊断开关开启时记录，累计 32 条或 8 KiB 后合并写一次。
fn append_panel_debug(text: &str) {
    if !diagnostic_log_enabled() {
        return;
    }
    let text = text.trim();
    if text.is_empty() {
        return;
    }
    let line: String = text.chars().take(500).collect();
    let entry = format!("{} page {}", log_timestamp(), line);
    let flush = {
        let Ok(mut pending) = PENDING_PANEL_LOG.lock() else {
            return;
        };
        pending.bytes = pending.bytes.saturating_add(entry.len() + 1);
        pending.lines.push(entry);
        if pending.lines.len() >= PANEL_DEBUG_BATCH_LINES
            || pending.bytes >= PANEL_DEBUG_BATCH_BYTES
        {
            Some((
                std::mem::take(&mut pending.lines),
                std::mem::take(&mut pending.dropped),
            ))
        } else {
            None
        }
    };
    if let Some((lines, dropped)) = flush {
        if let Ok(mut pending) = PENDING_PANEL_LOG.lock() {
            pending.bytes = 0;
        }
        if !write_panel_log_lines(&lines, dropped) {
            if let Ok(mut pending) = PENDING_PANEL_LOG.lock() {
                pending.dropped += lines.len() as u64 + dropped;
            }
        }
    }
}

/// 在已有生命周期事件中尽力刷出剩余详细日志，不额外创建定时器。
fn flush_panel_debug_log() {
    let (lines, dropped) = {
        let Ok(mut pending) = PENDING_PANEL_LOG.lock() else {
            return;
        };
        pending.bytes = 0;
        (
            std::mem::take(&mut pending.lines),
            std::mem::take(&mut pending.dropped),
        )
    };
    if lines.is_empty() && dropped == 0 {
        return;
    }
    if !write_panel_log_lines(&lines, dropped) {
        if let Ok(mut pending) = PENDING_PANEL_LOG.lock() {
            pending.dropped += lines.len() as u64 + dropped;
        }
    }
}

/// 清除插件私有目录下的诊断日志：清空内存缓冲，并截断已存在的 panel.log / broker.log。
fn clear_panel_logs() -> Result<(), Error> {
    if let Ok(mut pending) = PENDING_PANEL_LOG.lock() {
        pending.lines.clear();
        pending.bytes = 0;
        pending.dropped = 0;
    }
    let dir = host::fs::plugin_dir()?;
    let separator = if dir.contains('\\') { "\\" } else { "/" };
    for name in [PANEL_LOG_NAME, BROKER_LOG_NAME] {
        let path = format!("{dir}{separator}{name}");
        if host::fs::stat(&path).is_ok() {
            host::fs::write_file(&path, "")?;
        }
    }
    Ok(())
}

/// 结束某个透明代理会话；重复关闭或本来就没有会话时忽略错误。
fn quit_broker_session(key: &str) {
    if let Some(script) = broker_script_file() {
        let command = format!(
            "python3 {} stop --id {}",
            shell_quote(&script),
            shell_quote(&broker_session_name(key))
        );
        if run_shell(&command).is_none() {
            append_panel_log(&format!("broker stop failed key={key}"));
        }
    } else {
        append_panel_log(&format!("broker stop failed key={key}: script unavailable"));
    }
    // 兜底：broker 没连上、或智能体忽略 SIGTERM 时，按会话短号结束残留进程。
    let token = label_token_for_key(key);
    if token.is_empty() {
        return;
    }
    let name = format!("openidea-agents-{token}");
    let command = format!(
        "ps -Ao pid=,args= | awk -v n={} '$2 == n {{print $1}}' | while read p; do kill -9 \"$p\"; done",
        shell_quote(&name)
    );
    if run_shell(&command).is_none() {
        append_panel_log(&format!("fallback process kill failed key={key}"));
    }
}

/// 在主体编辑器区域打开一个 Web Tab；页面内部恰好创建一个 PTY。
/// 同一个 key 再次调用只会聚焦原来的窗口，不会创建第二个终端实例。
fn open_agent_terminal(
    key: &str,
    title: &str,
    program: &str,
    args: &[String],
    icon: &str,
    notify_pattern: &str,
    action_pattern: &str,
) -> Result<String, Error> {
    let program = program.trim();
    if program.is_empty() {
        return Err("智能体的命令不能为空。".into());
    }
    let params = serde_json::to_string(&TerminalTabParams {
        session_id: key.to_owned(),
        program: program.to_owned(),
        args: args.to_vec(),
        title: title.to_owned(),
        shells: shells().iter().map(|s| (*s).to_owned()).collect(),
        quick: enabled_quick_commands(),
        quick_position: load_quick_position(),
        broker_id: broker_session_name(key),
        broker_script: broker_script_file().unwrap_or_default(),
        label_token: label_token_for_key(key),
        notify_pattern: notify_pattern.trim().to_owned(),
        action_pattern: action_pattern.trim().to_owned(),
        scrollback: load_scrollback(),
        diagnostic_log: diagnostic_log_enabled(),
    })
    .map_err(|error| Error::Invalid(error.to_string()))?;
    let icon = icon.trim();
    let (tab_icon, icon_data) = if is_png_icon_data(icon) {
        (None, Some(icon.to_owned()))
    } else if icon.is_empty() {
        (Some("terminal".to_owned()), None)
    } else {
        (Some(icon.to_owned()), None)
    };
    host::open_web_tab(&WebTab {
        tab_id: WEB_TAB_ID.to_owned(),
        key: key.to_owned(),
        title: title.to_owned(),
        icon: tab_icon,
        icon_data,
        params: Some(params),
        badge: None,
        badge_tooltip: None,
        focus: true,
        placement: TabPlacement::Active,
    })?;
    // Web Tabs 没有原生 terminal operation id；key 就是唯一实例标识。
    Ok(String::new())
}

/// 编辑器标签的标题：只显示用户可读的纯会话标题。
fn session_tab_title(session: &Session) -> String {
    if session.title.trim().is_empty() {
        NEW_TITLE.to_owned()
    } else {
        session.title.trim().to_owned()
    }
}

/// 面板里的会话短号：用 id 的哈希取 4 位十六进制。
/// （id 是"毫秒时间戳 + 计数器"，直接取前几位在同一时间段内会撞号。）
fn short_id(id: &str) -> String {
    format!("{:04x}", fnv1a(id.as_bytes()) as u16)
}

/// 终端会话 key（`agent-<id>`）对应的进程名短号，与面板显示的 `#短号` 一致。
fn label_token_for_key(key: &str) -> String {
    short_id(key.strip_prefix("agent-").unwrap_or(key))
}

/// 会话对应智能体的触发消息通知关键字；旧配置为空时终端页使用默认关键字。
fn notify_pattern_for_session(session: &Session, agents: &[Agent]) -> String {
    agents
        .iter()
        .find(|agent| agent.command.trim() == session.command.trim())
        .map(|agent| agent.notify_pattern.trim().to_owned())
        .unwrap_or_default()
}

/// 会话对应智能体的需要用户操作关键字；旧配置为空时终端页使用默认关键字。
fn action_pattern_for_session(session: &Session, agents: &[Agent]) -> String {
    agents
        .iter()
        .find(|agent| agent.command.trim() == session.command.trim())
        .map(|agent| agent.action_pattern.trim().to_owned())
        .unwrap_or_default()
}

/// 返回会话实际使用的 SVG 图标；兼容旧会话记录中缺少 icon 字段的情况。
fn effective_session_icon(session: &Session, agents: &[Agent]) -> String {
    if !session.icon.trim().is_empty() {
        return session.icon.trim().to_owned();
    }
    agents
        .iter()
        .find(|agent| agent.name == session.agent)
        .map(|agent| agent.icon.trim().to_owned())
        .unwrap_or_default()
}

/// 退回 shell 时依次尝试的 shell（没授权的会被跳过）。
fn shells() -> &'static [&'static str] {
    &["zsh", "bash", "sh", "pwsh", "powershell"]
}

/// 渲染/推送面板数据：会话列表、智能体数量、项目名。
fn panel_data_from(ctx: &Invocation, sessions: &[Session]) -> Value {
    // 最新的会话排在最前面；只排序引用列表，不复制会话里的字符串和图标。
    let mut sorted: Vec<&Session> = sessions.iter().collect();
    sorted.sort_by(|a, b| {
        b.created_ms
            .cmp(&a.created_ms)
            .then_with(|| b.id.cmp(&a.id))
    });
    let agents = load_agents();
    let root = project_root(ctx);
    json!({
        "sessions": sorted
            .iter()
            .map(|session| json!({
                "id": session.id,
                "title": session.title,
                "agent": session.agent,
                "icon": effective_session_icon(session, &agents),
                "createdAt": session.created_ms,
                "running": session.running,
                "taskDone": session.task_done,
                "needsAction": session.needs_action,
                "short": short_id(&session.id),
            }))
            .collect::<Vec<_>>(),
        "agentCount": agents.len(),
        "project": root.as_deref().map(project_name).unwrap_or_default(),
    })
}

/// 把最新的会话数据推给面板页，不重建整个视图（搜索框和滚动位置都还在）。
fn push_sessions(ctx: &Invocation) {
    let sessions = load_sessions(ctx);
    push_sessions_from(ctx, &sessions);
}

fn push_sessions_from(ctx: &Invocation, sessions: &[Session]) {
    let data = panel_data_from(ctx, sessions);
    let _ = host::post_view_message(VIEW, &json!({ "op": "data", "data": data }).to_string());
}

/// 「最近会话」的数据：按最近使用时间倒序（老记录退回创建时间）。
fn recent_sessions_data(ctx: &Invocation) -> Vec<Value> {
    let mut sessions = load_sessions(ctx);
    sessions.sort_by(|a, b| {
        session_used_ms(b)
            .cmp(&session_used_ms(a))
            .then_with(|| b.created_ms.cmp(&a.created_ms))
            .then_with(|| b.id.cmp(&a.id))
    });
    let agents = load_agents();
    sessions
        .iter()
        .map(|session| {
            json!({
                "id": session.id,
                "title": session.title,
                "agent": session.agent,
                "icon": effective_session_icon(session, &agents),
                "running": session.running,
                "taskDone": session.task_done,
                "needsAction": session.needs_action,
                "short": short_id(&session.id),
                "usedAt": session_used_ms(session),
                "createdAt": session.created_ms,
            })
        })
        .collect()
}

/// 把最近会话列表推给「最近会话」对话框。
fn push_recent_sessions(ctx: &Invocation) -> Result<(), Error> {
    let sessions = recent_sessions_data(ctx);
    host::post_view_message(RECENT, &json!({ "op": "state", "sessions": sessions }).to_string())
}

/// 把当前配置推给带图标的智能体选择对话框。
fn push_picker_agents(agents: &[Agent]) -> Result<(), Error> {
    let agents: Vec<Value> = agents
        .iter()
        .map(|agent| {
            json!({
                "id": agent.id,
                "name": agent.name,
                "command": agent.command,
                "args": agent.args,
                "icon": agent.icon,
            })
        })
        .collect();
    host::post_view_message(
        PICKER,
        &json!({ "op": "state", "agents": agents }).to_string(),
    )
}

/// 配置对话框的状态回执：两个标签页的数据一起回。
fn post_dialog_state(status: &str) -> Result<(), Error> {
    let agents: Vec<Value> = load_agents()
        .iter()
        .map(|agent| {
            json!({
                "id": agent.id,
                "name": agent.name,
                "command": agent.command,
                "args": agent.args,
                "icon": agent.icon,
                "notify_pattern": agent.notify_pattern,
                "action_pattern": agent.action_pattern,
            })
        })
        .collect();
    let quick: Vec<Value> = load_quick_commands()
        .iter()
        .map(|command| {
            json!({
                "id": command.id,
                "name": command.name,
                "content": command.content,
                "enabled": command.enabled,
            })
        })
        .collect();
    host::post_view_message(
        DIALOG,
        &json!({
            "op": "state",
            "status": status,
            "agents": agents,
            "quick": quick,
            "scrollback": load_scrollback(),
            "diagnostic_log": diagnostic_log_enabled(),
        })
        .to_string(),
    )
}

fn post_dialog_error(message: &str) -> Result<(), Error> {
    host::post_view_message(
        DIALOG,
        &json!({ "op": "error", "message": message }).to_string(),
    )
}

/// 当前窗口项目的根目录；没有项目或没有 project.read 时为空。
fn project_root(ctx: &Invocation) -> Option<String> {
    ctx.project()
        .and_then(|project| project.root().ok())
        .filter(|root| !root.trim().is_empty())
}

/// 会话按项目隔离：键由项目根目录算出，换项目就换一桶。
fn bucket_key(root: Option<&str>) -> String {
    match root {
        Some(root) => format!("{SESSIONS_PREFIX}{:016x}", fnv1a(root.as_bytes())),
        None => format!("{SESSIONS_PREFIX}no-project"),
    }
}

fn load_agents() -> Vec<Agent> {
    host::storage::get(AGENTS_KEY)
        .ok()
        .flatten()
        .and_then(|raw| serde_json::from_str::<Vec<Agent>>(&raw).ok())
        .unwrap_or_default()
}

fn save_agents(agents: &[Agent]) -> Result<(), Error> {
    let raw = serde_json::to_string(agents).map_err(|error| Error::Invalid(error.to_string()))?;
    host::storage::set(AGENTS_KEY, &raw)
}

fn load_quick_commands() -> Vec<QuickCommand> {
    host::storage::get(QUICK_KEY)
        .ok()
        .flatten()
        .and_then(|raw| serde_json::from_str::<Vec<QuickCommand>>(&raw).ok())
        .unwrap_or_default()
}

fn save_quick_commands(commands: &[QuickCommand]) -> Result<(), Error> {
    let raw = serde_json::to_string(commands).map_err(|error| Error::Invalid(error.to_string()))?;
    host::storage::set(QUICK_KEY, &raw)
}

fn history_key(tab_key: &str) -> String {
    format!("{HISTORY_PREFIX}{tab_key}")
}

fn load_history(tab_key: &str) -> Vec<String> {
    host::storage::get(&history_key(tab_key))
        .ok()
        .flatten()
        .and_then(|raw| serde_json::from_str::<Vec<String>>(&raw).ok())
        .unwrap_or_default()
}

fn append_history(tab_key: &str, text: &str) -> Result<(), Error> {
    let text = text.trim();
    if text.is_empty() {
        return Ok(());
    }
    let mut entries = load_history(tab_key);
    // 连续两条一样（比如重复执行同一条命令）也保留，和终端历史一致。
    entries.push(text.to_owned());
    let excess = entries.len().saturating_sub(HISTORY_LIMIT);
    if excess > 0 {
        entries.drain(0..excess);
    }
    let raw = serde_json::to_string(&entries).map_err(|error| Error::Invalid(error.to_string()))?;
    host::storage::set(&history_key(tab_key), &raw)
}

/// 会话被删掉时顺手清掉它的命令历史，避免存储里残留。
fn clear_history(tab_key: &str) {
    let _ = host::storage::delete(&history_key(tab_key));
}

fn completion_key(tab_key: &str) -> String {
    format!("{COMPLETION_PREFIX}{tab_key}")
}

fn attention_key(tab_key: &str) -> String {
    format!("{ATTENTION_PREFIX}{tab_key}")
}

/// 按会话保存已提醒的轮次，兼容旧版本的行指纹。
const NOTIFIED_LINES_PREFIX: &str = "notified-lines:";
const NOTIFIED_LINES_LIMIT: usize = 500;

fn notified_lines_key(tab_key: &str) -> String {
    format!("{NOTIFIED_LINES_PREFIX}{tab_key}")
}

fn load_notified_lines(tab_key: &str) -> Vec<String> {
    host::storage::get(&notified_lines_key(tab_key))
        .ok()
        .flatten()
        .and_then(|raw| serde_json::from_str::<Vec<String>>(&raw).ok())
        .unwrap_or_default()
}

/// 同一提交只接收一次结果。缓存里仍保留上下文指纹和行号用于排查重绘，
/// 新一轮即使两者完全相同也能立即通知。旧页面没有轮次，沿用内容指纹。
fn remember_notification(tab_key: &str, message: &Value, op: &str, summary: &str) -> bool {
    let turn = message["turn"].as_str().unwrap_or_default();
    let context = message["context"].as_str().unwrap_or_default();
    let line = message["line"].as_u64().unwrap_or(0);
    let fingerprint = completion_fingerprint(&format!("{summary}\n{context}"));
    let prefix = if turn.is_empty() {
        format!("{op}:{fingerprint}:")
    } else {
        format!("turn:{}:", completion_fingerprint(turn))
    };
    let mut entries = load_notified_lines(tab_key);
    if entries.iter().any(|item| item.starts_with(&prefix)) {
        append_panel_debug(&format!(
            "notification-dedup op={op} key={tab_key} turn={turn} line={line}"
        ));
        return false;
    }
    entries.push(format!("{prefix}{op}:{fingerprint}:{line}"));
    let excess = entries.len().saturating_sub(NOTIFIED_LINES_LIMIT);
    entries.drain(0..excess);
    if let Ok(raw) = serde_json::to_string(&entries) {
        let _ = host::storage::set(&notified_lines_key(tab_key), &raw);
    }
    true
}

fn completion_fingerprint(summary: &str) -> String {
    format!("{:016x}", fnv1a(summary.as_bytes()))
}

/// 一条任务完成去重记录：完整状态行的指纹、原文与记录时间。
#[derive(Clone, Debug, Serialize, Deserialize)]
struct CompletionRecord {
    fingerprint: String,
    summary: String,
    #[serde(default)]
    at_ms: u64,
}

/// 很短时间窗内重复的同一提示（整屏重绘/重放）才去重；跨过时间窗的同文本新事件照常提醒。
const NOTIFY_DEDUP_WINDOW_MS: u64 = 2_000;

fn completion_dedup_hit(records: &[CompletionRecord], fingerprint: &str, now_ms: u64) -> bool {
    records.iter().any(|record| {
        record.fingerprint == fingerprint && now_ms.saturating_sub(record.at_ms) < NOTIFY_DEDUP_WINDOW_MS
    })
}

fn notify_task_done(tab_key: &str, message: &Value, ctx: &Invocation) {
    notify_session(tab_key, message, ctx, false);
}

fn notify_needs_action(tab_key: &str, message: &Value, ctx: &Invocation) {
    notify_session(tab_key, message, ctx, true);
}

fn notify_session(tab_key: &str, message: &Value, ctx: &Invocation, needs_action: bool) {
    let Some(summary) = message["summary"]
        .as_str()
        .map(str::trim)
        .filter(|text| !text.is_empty())
    else {
        return;
    };
    let summary: String = summary.chars().take(COMPLETION_SUMMARY_LIMIT).collect();
    let line = message["line"].as_u64().unwrap_or(0);
    let turn = message["turn"].as_str().unwrap_or_default();
    let (op, level, label) = if needs_action {
        ("needs-action", NotificationLevel::Warning, "需要你操作")
    } else {
        ("task-done", NotificationLevel::Info, "任务完成")
    };
    let fresh = remember_notification(tab_key, message, op, &summary);
    // 过期轮次不能覆盖新任务的运行状态。兼容旧页面重发状态的行为。
    if !fresh && !turn.is_empty() {
        return;
    }
    let changed = if needs_action {
        mark_session_needs_action(ctx, tab_key)
    } else {
        mark_session_task_done(ctx, tab_key)
    };
    if changed {
        push_sessions(ctx);
    }
    if !fresh {
        return;
    }
    // 只有不带轮次的旧页面才需要短时间窗去重。
    if turn.is_empty() {
        let (key, fingerprint, limit) = if needs_action {
            let context = message["context"].as_str().unwrap_or_default();
            (attention_key(tab_key), completion_fingerprint(&format!("{summary}\n{context}")), ATTENTION_LIMIT)
        } else {
            (completion_key(tab_key), completion_fingerprint(&summary), COMPLETION_LIMIT)
        };
        let mut records: Vec<CompletionRecord> = host::storage::get(&key)
            .ok()
            .flatten()
            .and_then(|raw| serde_json::from_str(&raw).ok())
            .unwrap_or_default();
        let now = now_ms();
        if completion_dedup_hit(&records, &fingerprint, now) {
            append_panel_debug(&format!("notification-dedup op={op} key={tab_key}"));
            return;
        }
        records.push(CompletionRecord {
            fingerprint,
            summary: summary.clone(),
            at_ms: now,
        });
        records.drain(0..records.len().saturating_sub(limit));
        if let Ok(raw) = serde_json::to_string(&records) {
            let _ = host::storage::set(&key, &raw);
        }
    }
    let session = load_sessions(ctx)
        .into_iter()
        .find(|session| session.key == tab_key);
    let session_title = session
        .as_ref()
        .map(session_tab_title)
        .unwrap_or_default();
    let agent_name = session
        .as_ref()
        .map(|session| session.agent.trim())
        .filter(|name| !name.is_empty())
        .unwrap_or("智能体")
        .to_owned();
    let body = if session_title.is_empty() {
        summary.clone()
    } else {
        format!("{session_title}：{summary}")
    };
    let title = format!("{agent_name} {label}");
    let action = NotificationAction::new("查看会话", "focus-terminal").argument(tab_key);
    append_panel_debug(&format!(
        "notification-dispatch op={op} key={tab_key} turn={turn} line={line}"
    ));
    if host::notify_with_actions(level, &title, &body, &[action]).is_err() {
        host::notify(level, &title, &body);
    }
}

/// 会话被删掉时顺手清掉它的任务完成与待操作提示去重记录。
fn clear_completions(tab_key: &str) {
    let _ = host::storage::delete(&completion_key(tab_key));
    let _ = host::storage::delete(&attention_key(tab_key));
    let _ = host::storage::delete(&notified_lines_key(tab_key));
}

fn load_quick_position() -> Option<QuickPosition> {
    host::storage::get(QUICK_POSITION_KEY)
        .ok()
        .flatten()
        .and_then(|raw| serde_json::from_str::<QuickPosition>(&raw).ok())
}

fn save_quick_position(position: QuickPosition) -> Result<(), Error> {
    let raw =
        serde_json::to_string(&position).map_err(|error| Error::Invalid(error.to_string()))?;
    host::storage::set(QUICK_POSITION_KEY, &raw)
}

/// 终端页面只展示启用中的快捷指令。
fn enabled_quick_commands() -> Vec<QuickCommand> {
    load_quick_commands()
        .into_iter()
        .filter(|command| command.enabled)
        .collect()
}

/// 比较两份快捷指令配置是否等价（用于保存后判断是否需要广播）。
fn same_quick_commands(a: &[QuickCommand], b: &[QuickCommand]) -> bool {
    a.len() == b.len()
        && a.iter().zip(b.iter()).all(|(x, y)| {
            x.id == y.id
                && x.name == y.name
                && x.content == y.content
                && x.enabled == y.enabled
        })
}

/// 推给终端页面的快捷指令消息（只含启用中的）。
fn quick_commands_message() -> String {
    let commands: Vec<Value> = enabled_quick_commands()
        .iter()
        .map(|command| {
            json!({
                "id": command.id,
                "name": command.name,
                "content": command.content,
            })
        })
        .collect();
    json!({ "op": "quick-commands", "commands": commands }).to_string()
}

/// 把最新的快捷指令推给所有打开着的终端页面。
fn push_quick_commands(ctx: &Invocation) {
    let payload = quick_commands_message();
    for session in load_sessions(ctx) {
        let _ = host::post_tab_message(WEB_TAB_ID, &session.key, &payload);
    }
}

/// 校验并规范化对话框提交的快捷指令；名称和内容都空的条目直接丢掉。
fn parse_quick_commands(list: &[Value]) -> Result<Vec<QuickCommand>, String> {
    let mut commands: Vec<QuickCommand> = Vec::new();
    for (index, item) in list.iter().enumerate() {
        let name = item["name"].as_str().unwrap_or_default().trim();
        let content = item["content"].as_str().unwrap_or_default().trim();
        if name.is_empty() && content.is_empty() {
            continue;
        }
        if name.is_empty() {
            return Err(format!("第 {} 条快捷指令缺少名称。", index + 1));
        }
        if content.is_empty() {
            return Err(format!("快捷指令「{name}」缺少指令内容。"));
        }
        if commands.iter().any(|command| command.name == name) {
            return Err(format!("快捷指令名称「{name}」重复了。"));
        }
        let existing = item["id"].as_str().unwrap_or_default().trim();
        let id = if existing.is_empty() {
            new_id()
        } else {
            existing.to_owned()
        };
        commands.push(QuickCommand {
            id,
            name: name.to_owned(),
            content: content.to_owned(),
            enabled: item["enabled"].as_bool().unwrap_or(true),
        });
    }
    Ok(commands)
}

/// 终端页面拖动排序：按页面给出的顺序保存，未知 id 忽略，未出现的保持原顺序追加在后。
fn reorder_quick_commands(ids: &[String]) -> Result<(), Error> {
    let mut commands = load_quick_commands();
    let mut ordered: Vec<QuickCommand> = Vec::with_capacity(commands.len());
    for id in ids {
        if let Some(index) = commands.iter().position(|command| &command.id == id) {
            ordered.push(commands.remove(index));
        }
    }
    ordered.append(&mut commands);
    save_quick_commands(&ordered)
}

/// 读出系统剪贴板里被复制文件的绝对路径（支持多选）。
/// 浏览器出于安全限制拿不到复制文件的真实路径，只能借已授权的 shell 问操作系统。
fn clipboard_file_paths() -> Vec<String> {
    let dir = host::fs::plugin_dir().unwrap_or_default();
    let windows = dir.contains('\\') || dir.as_bytes().get(1) == Some(&b':');
    let commands: Vec<&str> = if windows {
        vec![WINDOWS_CLIPBOARD_PATHS]
    } else {
        vec![
            MAC_CLIPBOARD_PATHS,
            X11_CLIPBOARD_PATHS,
            WAYLAND_CLIPBOARD_PATHS,
        ]
    };
    for command in commands {
        let Some(output) = run_shell(command) else {
            continue;
        };
        let paths = parse_clipboard_paths(&output);
        if !paths.is_empty() {
            return paths;
        }
    }
    Vec::new()
}

/// 把剪贴板命令的输出解析成路径列表：一行一个，去掉空行和重复项，
/// 兼容 file:// URI（Linux 的 text/uri-list 用 URI 表示文件）。
fn parse_clipboard_paths(output: &str) -> Vec<String> {
    let mut paths: Vec<String> = Vec::new();
    for line in output.lines() {
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        let path = match line.strip_prefix("file://") {
            Some(rest) => {
                let rest = rest.strip_prefix("localhost").unwrap_or(rest);
                percent_decode(rest)
            }
            None => line.to_owned(),
        };
        if !path.is_empty() && !paths.contains(&path) {
            paths.push(path);
        }
    }
    paths
}

/// 解开 URI 里的 %XX 转义（file:///a%20b → /a b）。
fn percent_decode(text: &str) -> String {
    let bytes = text.as_bytes();
    let mut out: Vec<u8> = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index] == b'%'
            && index + 2 < bytes.len()
            && let Ok(hex) = std::str::from_utf8(&bytes[index + 1..index + 3])
            && let Ok(value) = u8::from_str_radix(hex, 16)
        {
            out.push(value);
            index += 3;
            continue;
        }
        out.push(bytes[index]);
        index += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// 终端里粘贴的图片：解码 base64，按图片真实格式写进插件私有目录，返回绝对路径。
/// 私有目录（fs::plugin_dir）里的文件不需要 fs.* 授权，所以插件不必新增权限。
fn save_pasted_image(_mime: &str, data: &str) -> Result<String, Error> {
    let bytes = decode_base64(data)
        .ok_or_else(|| Error::Invalid("图片数据不是合法的 base64。".to_owned()))?;
    if bytes.is_empty() {
        return Err("剪贴板里的图片是空的。".into());
    }
    if bytes.len() > MAX_PASTED_IMAGE_BYTES {
        return Err(format!("图片超过 {} MB，没有保存。", MAX_PASTED_IMAGE_BYTES >> 20).into());
    }
    // 扩展名按文件头判断，比信任前端传的 MIME 可靠。
    let Some(extension) = image_extension(&bytes) else {
        return Err("只支持粘贴 PNG、JPEG、GIF、WebP 图片。".into());
    };
    let dir = host::fs::plugin_dir()?;
    let separator = if dir.contains('\\') { "\\" } else { "/" };
    let path = format!("{dir}{separator}pasted-{}.{extension}", new_id());
    host::fs::write_bytes(&path, &bytes)?;
    Ok(path)
}

/// 粘贴文本临时文件按会话隔离：文件名带会话 key 的短哈希，关闭会话时按它清理。
fn pasted_text_session_token(key: &str) -> String {
    format!("{:08x}", fnv1a(key.as_bytes()) as u32)
}

/// 当前工程的临时文件目录；没有打开工程时不创建文件。
fn pasted_text_dir(ctx: &Invocation) -> Option<String> {
    let root = project_root(ctx)?;
    let separator = if root.contains('\\') { "\\" } else { "/" };
    Some(format!("{root}{separator}.openidea"))
}

fn ensure_pasted_text_dir(ctx: &Invocation) -> Result<String, Error> {
    let dir = pasted_text_dir(ctx).ok_or_else(|| "没有打开工程，无法保存临时文件。".to_owned())?;
    let command = format!("mkdir -p {}", shell_quote(&dir));
    if run_shell(&command).is_none() {
        return Err("无法创建当前工程的 .openidea 目录，请检查 shell 权限。".into());
    }
    Ok(dir)
}

/// 粘贴的大段文本：写进当前工程 .openidea 的临时文本文件。
fn save_pasted_text(key: &str, text: &str, ctx: &Invocation) -> Result<String, Error> {
    if text.is_empty() { return Err("剪贴板里的文本是空的。".into()); }
    if text.len() > MAX_PASTED_TEXT_BYTES {
        return Err(format!("粘贴文本超过 {} MB，没有保存。", MAX_PASTED_TEXT_BYTES >> 20).into());
    }
    ensure_pasted_text_dir(ctx)?;
    let root = project_root(ctx).unwrap_or_default();
    let relative = format!(".openidea/{PASTED_TEXT_PREFIX}{}-{}.txt", pasted_text_session_token(key), new_id());
    let Some(project) = ctx.project() else { return Err("没有打开工程，无法保存临时文件。".into()); };
    project.write_file(&relative, text)?;
    let separator = if root.contains('\\') { "\\" } else { "/" };
    Ok(format!("{root}{separator}{relative}"))
}

fn pasted_text_path_valid(ctx: &Invocation, path: &str) -> bool {
    let Some(dir) = pasted_text_dir(ctx) else { return false; };
    let separator = if dir.contains('\\') { "\\" } else { "/" };
    let prefix = format!("{dir}{separator}{PASTED_TEXT_PREFIX}");
    let Some(name) = path.strip_prefix(&prefix) else { return false; };
    !name.is_empty() && !name.contains('/') && !name.contains('\\') && !name.contains("..") && name.ends_with(".txt")
}

fn remove_pasted_text_paths(ctx: &Invocation, paths: &[String]) -> bool {
    let mut command = String::new();
    for path in paths {
        if pasted_text_path_valid(ctx, path) { command.push_str(&format!("rm -f {} 2>/dev/null; ", shell_quote(path))); }
    }
    if command.is_empty() { return true; }
    if run_shell(&command).is_none() { append_panel_log("paste text cleanup failed: shell unavailable"); return false; }
    true
}

fn cleanup_pasted_texts(ctx: &Invocation, paths: &[Value]) {
    let list: Vec<String> = paths.iter().filter_map(|path| path.as_str().map(str::to_owned)).collect();
    remove_pasted_text_paths(ctx, &list);
}

/// 从当前工程 .openidea 目录列出粘贴文本临时文件。
fn pasted_text_files(ctx: &Invocation) -> Vec<(String, String, u64, Option<u64>)> {
    let Some(project) = ctx.project() else { return Vec::new(); };
    let Some(root) = project_root(ctx) else { return Vec::new(); };
    let output = run_shell(&format!("find {} -maxdepth 1 -type f -name '{}*.txt' -print", shell_quote(&format!("{root}/.openidea")), PASTED_TEXT_PREFIX)).unwrap_or_default();
    let separator = if root.contains('\\') { "\\" } else { "/" };
    output.lines().filter_map(|line| {
        let path = line.trim().to_owned();
        let name = path.rsplit(|c| c == '/' || c == '\\').next()?.to_owned();
        if !name.starts_with(PASTED_TEXT_PREFIX) || !name.ends_with(".txt") || !pasted_text_path_valid(ctx, &path) { return None; }
        let relative = format!(".openidea/{name}");
        let stat = project.stat(&relative).ok();
        Some((format!("{root}{separator}.openidea{separator}{name}"), name, stat.as_ref().map(|v| v.size).unwrap_or(0), stat.and_then(|v| v.modified)))
    }).collect()
}

fn cleanup_session_pasted_texts(ctx: &Invocation, key: &str) {
    let prefix = format!("{PASTED_TEXT_PREFIX}{}-", pasted_text_session_token(key));
    let paths: Vec<String> = pasted_text_files(ctx).into_iter().filter(|(_, name, _, _)| name.starts_with(&prefix)).map(|(path, _, _, _)| path).collect();
    if !paths.is_empty() { remove_pasted_text_paths(ctx, &paths); }
}

fn cleanup_stale_pasted_texts(ctx: &Invocation) {
    let now_secs = now_ms() / 1000;
    let paths: Vec<String> = pasted_text_files(ctx).into_iter().filter(|(_, _, _, modified)| !modified.is_some_and(|value| now_secs.saturating_sub(value) < PASTE_TEXT_MAX_AGE_SECS)).map(|(path, _, _, _)| path).collect();
    if !paths.is_empty() { remove_pasted_text_paths(ctx, &paths); }
}

fn run_paste_cleanup_now(ctx: &Invocation) {
    cleanup_stale_pasted_texts(ctx);
    let _ = host::storage::set(PASTE_CLEANUP_KEY, &now_ms().to_string());
}

/// 按文件头识别图片格式，返回保存用的扩展名。
fn image_extension(bytes: &[u8]) -> Option<&'static str> {
    if bytes.starts_with(&[0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A]) {
        return Some("png");
    }
    if bytes.starts_with(&[0xFF, 0xD8, 0xFF]) {
        return Some("jpg");
    }
    if bytes.starts_with(b"GIF87a") || bytes.starts_with(b"GIF89a") {
        return Some("gif");
    }
    if bytes.len() > 12 && bytes.starts_with(b"RIFF") && &bytes[8..12] == b"WEBP" {
        return Some("webp");
    }
    None
}

/// 标准 base64 解码：忽略空白和换行，遇到填充符停止；含非法字符时返回 None。
fn decode_base64(text: &str) -> Option<Vec<u8>> {
    const ALPHABET: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut lookup = [0xFFu8; 256];
    for (index, byte) in ALPHABET.iter().enumerate() {
        lookup[*byte as usize] = index as u8;
    }
    let mut out: Vec<u8> = Vec::with_capacity(text.len() / 4 * 3);
    let mut buffer: u32 = 0;
    let mut bits: u32 = 0;
    for byte in text.bytes() {
        if byte == b'=' {
            break;
        }
        if matches!(byte, b'\n' | b'\r' | b' ' | b'\t') {
            continue;
        }
        let value = lookup[byte as usize];
        if value == 0xFF {
            return None;
        }
        buffer = (buffer << 6) | u32::from(value);
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            out.push((buffer >> bits) as u8);
            buffer &= (1 << bits) - 1;
        }
    }
    Some(out)
}

/// 从 JSON 数组里取出字符串列表（快捷指令拖动后的 id 顺序）。
fn string_list(value: &Value) -> Vec<String> {
    value
        .as_array()
        .map(|list| {
            list.iter()
                .filter_map(|item| item.as_str().map(str::to_owned))
                .collect()
        })
        .unwrap_or_default()
}

fn load_sessions(ctx: &Invocation) -> Vec<Session> {
    let root = project_root(ctx);
    let key = bucket_key(root.as_deref());
    host::storage::get(&key)
        .ok()
        .flatten()
        .and_then(|raw| serde_json::from_str::<Vec<Session>>(&raw).ok())
        .unwrap_or_default()
}

fn save_sessions(ctx: &Invocation, sessions: &[Session]) -> Result<(), Error> {
    let root = project_root(ctx);
    let key = bucket_key(root.as_deref());
    // 旧会话没有 project_root：在所属项目里保存时回填，进程列表才能显示项目。
    let mut filled: Vec<Session> = sessions.to_vec();
    if let Some(root) = &root {
        for session in &mut filled {
            if session.project_root.is_empty() {
                session.project_root = root.clone();
            }
        }
    }
    let raw = serde_json::to_string(&filled).map_err(|error| Error::Invalid(error.to_string()))?;
    host::storage::set(&key, &raw)
}

/// 所有项目的会话按进程短号索引到 (项目目录名, 智能体名称)，供进程列表标注归属。
fn session_info_by_token() -> HashMap<String, (String, String)> {
    let Ok(keys) = host::storage::keys(SESSIONS_PREFIX) else {
        return HashMap::new();
    };
    let mut infos = HashMap::new();
    for key in keys {
        let Ok(Some(raw)) = host::storage::get(&key) else {
            continue;
        };
        let Ok(sessions) = serde_json::from_str::<Vec<Session>>(&raw) else {
            continue;
        };
        for session in sessions {
            let root = session.project_root.trim_end_matches(|c| c == '/' || c == '\\');
            let name = root.rsplit(|c| c == '/' || c == '\\').next().unwrap_or_default();
            if !name.is_empty() {
                infos.insert(short_id(&session.id), (name.to_owned(), session.agent.clone()));
            }
        }
    }
    infos
}

/// 所有项目的会话按粘贴临时文件 token 索引到 (会话短号, 项目目录名, 智能体名称)。
fn session_info_by_paste_token() -> HashMap<String, (String, String, String)> {
    let Ok(keys) = host::storage::keys(SESSIONS_PREFIX) else {
        return HashMap::new();
    };
    let mut infos = HashMap::new();
    for key in keys {
        let Ok(Some(raw)) = host::storage::get(&key) else {
            continue;
        };
        let Ok(sessions) = serde_json::from_str::<Vec<Session>>(&raw) else {
            continue;
        };
        for session in sessions {
            let root = session.project_root.trim_end_matches(|c| c == '/' || c == '\\');
            let project = root.rsplit(|c| c == '/' || c == '\\').next().unwrap_or_default();
            infos.insert(
                pasted_text_session_token(&session.key),
                (
                    format!("#{}", short_id(&session.id)),
                    project.to_owned(),
                    session.agent.clone(),
                ),
            );
        }
    }
    infos
}

/// 回传临时文件列表给配置对话框：按修改时间倒序，附所属会话短号、项目和智能体。
fn post_pasted_files(ctx: &Invocation, status: &str) -> Result<(), Error> {
    let sessions = session_info_by_paste_token();
    let mut files = pasted_text_files(ctx);
    files.sort_by(|a, b| b.3.unwrap_or(0).cmp(&a.3.unwrap_or(0)));
    let items: Vec<Value> = files
        .into_iter()
        .map(|(path, name, size, modified)| {
            let rest = name.strip_prefix(PASTED_TEXT_PREFIX).unwrap_or_default();
            let token = rest.split('-').next().unwrap_or_default();
            let info = sessions.get(token);
            json!({
                "path": path,
                "name": name,
                "size": size,
                "modified": modified.unwrap_or(0),
                "session": info.map(|item| item.0.clone()).unwrap_or_default(),
                "project": info.map(|item| item.1.clone()).unwrap_or_default(),
                "agent": info.map(|item| item.2.clone()).unwrap_or_default(),
            })
        })
        .collect();
    host::post_view_message(
        DIALOG,
        &json!({ "op": "pasted-files", "items": items, "status": status }).to_string(),
    )
}

/// 按 shell 规则拆分参数：空白分开，单/双引号保留空格，反斜杠转义。
fn parse_args(raw: &str) -> Vec<String> {
    let mut args = Vec::new();
    let mut current = String::new();
    let mut started = false;
    let mut quote: Option<char> = None;
    let mut escaped = false;
    for ch in raw.chars() {
        if escaped {
            current.push(ch);
            escaped = false;
            continue;
        }
        match quote {
            Some(q) => {
                if ch == q {
                    quote = None;
                } else if ch == '\\' && q == '"' {
                    escaped = true;
                } else {
                    current.push(ch);
                }
            }
            None => match ch {
                '\'' | '"' => {
                    quote = Some(ch);
                    started = true;
                }
                '\\' => {
                    escaped = true;
                    started = true;
                }
                c if c.is_whitespace() => {
                    if started {
                        args.push(std::mem::take(&mut current));
                        started = false;
                    }
                }
                c => {
                    current.push(c);
                    started = true;
                }
            },
        }
    }
    if started {
        args.push(current);
    }
    args
}

fn shell_quote(token: &str) -> String {
    let safe = !token.is_empty()
        && token
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || "-_./:=@+,%".contains(c));
    if safe {
        token.to_owned()
    } else {
        format!("'{}'", token.replace('\'', "'\\''"))
    }
}

fn project_name(root: &str) -> String {
    root.trim_end_matches(['/', '\\'])
        .rsplit(['/', '\\'])
        .next()
        .unwrap_or(root)
        .to_owned()
}

/// 嵌进 script 标签的 JSON：把能提前结束脚本或换行的字符转义掉。
fn script_json(json: &str) -> String {
    json.replace('&', "\\u0026")
        .replace('<', "\\u003c")
        .replace('>', "\\u003e")
        .replace('\u{2028}', "\\u2028")
        .replace('\u{2029}', "\\u2029")
}

/// 把模板里的 `{id}` 换成真实的会话 id，再按 shell 规则拆分。
fn with_id(template: &str, sid: &str) -> Vec<String> {
    parse_args(&template.replace("{id}", sid))
}

/// 跑智能体自己的「id 命令」，取它输出的最后一行当会话 id。
/// 用已授权的 shell 读智能体的存储，不给插件额外申请 fs.read。
/// 已经被别的会话占用的会话 id（跳过 `except` 这一条）。
fn claimed_sids(sessions: &[Session], except: Option<usize>) -> Vec<String> {
    sessions
        .iter()
        .enumerate()
        .filter(|(index, session)| Some(*index) != except && !session.sid.is_empty())
        .map(|(_, session)| session.sid.clone())
        .collect()
}

/// 从命令输出（`<修改时间秒> <会话 id>`，最新在前）里挑第一个：
/// 有效、没被别的会话占用、而且文件是在这个会话创建之后才写的。
fn resolve_sid(template: &str, root: &str, claimed: &[String], created_ms: u64) -> Option<String> {
    let output = run_agent_command(template, root, "")?;
    pick_unclaimed(&output, claimed, created_ms)
}

fn pick_unclaimed(output: &str, claimed: &[String], created_ms: u64) -> Option<String> {
    output.lines().find_map(|line| {
        let (modified, id) = line.trim().split_once(char::is_whitespace)?;
        let modified_ms = modified.parse::<u64>().ok()?.saturating_mul(1000);
        // 比会话创建时间还早的文件是别的旧会话留下的，不能要。
        if modified_ms.saturating_add(2_000) < created_ms {
            return None;
        }
        let id = id.trim();
        (is_session_id(id) && !claimed.iter().any(|claimed| claimed == id)).then(|| id.to_owned())
    })
}

/// 跑一条内置的智能体命令，返回它的 stdout（用已授权的 shell，不需要 fs.read）。
/// `{root}` `{slug}` `{bare}` `{sid}` 会被替换。
fn run_agent_command(template: &str, root: &str, sid: &str) -> Option<String> {
    let command = template
        .replace("{root}", &shell_quote(root))
        .replace("{slug}", &slugify(root))
        .replace("{bare}", slugify(root).trim_start_matches('-'))
        .replace("{sid}", &shell_quote(sid));
    run_shell(&command)
}

/// 用已授权的 shell 跑一条命令，返回 stdout。
fn run_shell(command: &str) -> Option<String> {
    let command = command.trim();
    if command.is_empty() {
        return None;
    }
    for shell in shells() {
        match host::run_process(shell, &["-c".to_owned(), command.to_owned()], None) {
            Ok(output) => return Some(output.stdout),
            // 这个 shell 没授权，换下一个。
            Err(Error::Denied(_)) => continue,
            _ => return None,
        }
    }
    None
}

/// 列出名称以 openidea-agents- 开头的智能体进程：pid / 运行时长 / 进程名。
/// 优先用代理脚本按记录的智能体 pid 匹配（兼容 codex 等 exec 后会改名的 CLI），
/// 代理不可用或输出异常时回退到 ps 名称匹配。没有可用 shell 时返回 None。
fn list_agent_processes() -> Option<Vec<Value>> {
    if let Some(script) = broker_script_file() {
        let command = format!("python3 {} list", shell_quote(&script));
        if let Some(output) = run_shell(&command) {
            if let Ok(Value::Array(items)) = serde_json::from_str::<Value>(output.trim()) {
                return Some(items);
            }
        }
    }
    let command = "ps -Ao pid=,etime=,args= | awk '$3 ~ /^openidea-agents-[A-Za-z0-9-]+$/ {printf \"%s\\t%s\\t%s\\n\", $1, $2, $3}'";
    let output = run_shell(command)?;
    Some(
        output
            .lines()
            .filter_map(|line| {
                let mut parts = line.split('\t');
                let pid = parts.next()?.trim();
                let elapsed = parts.next()?.trim();
                let name = parts.next()?.trim();
                if pid.is_empty() || name.is_empty() {
                    return None;
                }
                Some(json!({ "pid": pid, "elapsed": elapsed, "name": name }))
            })
            .collect(),
    )
}

/// 一次 shell 调用读完这一批会话各自的标题：`sid<TAB>title`。
fn read_titles(template: &str, root: &str, sids: &[String]) -> Vec<(String, String)> {
    if sids.is_empty() {
        return Vec::new();
    }
    // 模板里的 {sid} 换成当前循环变量 "$s"，再把每个 sid 的输出前缀上它自己。
    let inner = template
        .replace("{root}", &shell_quote(root))
        .replace("{slug}", &slugify(root))
        .replace("{bare}", slugify(root).trim_start_matches('-'))
        .replace("{sid}", "\"$s\"");
    let list = sids
        .iter()
        .map(|sid| shell_quote(sid))
        .collect::<Vec<_>>()
        .join(" ");
    let command = format!(
        "for s in {list}; do o=$({inner}); [ -n \"$o\" ] && printf '%s\\t%s\\n' \"$s\" \"$o\"; done"
    );
    let Some(output) = run_shell(&command) else {
        return Vec::new();
    };
    output
        .lines()
        .filter_map(|line| {
            let (sid, title) = line.split_once('\t')?;
            Some((sid.trim().to_owned(), title.trim().to_owned()))
        })
        .collect()
}

/// 一次同步的结果：SID 变化不展示在面板上，标题变化才需要推送面板。
#[derive(Default)]
struct SyncResult {
    sid_changed: bool,
    title_changed: bool,
}

/// 在当前会话快照上执行标题同步：同轮按命令模板复用 SID 探测，先保存成功再回写标签。
fn sync_sessions(
    ctx: &Invocation,
    root: Option<&str>,
    sessions: &mut Vec<Session>,
    do_id: bool,
    do_title: bool,
    recent_renames: &mut std::collections::HashMap<String, (String, u64)>,
    now: u64,
) -> SyncResult {
    let Some(root) = root else {
        return SyncResult::default();
    };
    let mut result = SyncResult::default();
    recent_renames.retain(|_, (_, until)| *until > now);
    // 只记录实际变更的下标和旧值，保存失败时逆序恢复，避免整表深拷贝。
    let mut sid_changes: Vec<(usize, String)> = Vec::new();
    let mut title_changes: Vec<(usize, String)> = Vec::new();

    // 先把还没绑定会话 id 的运行中会话绑到它自己的 id 上（挑一个还没被占用的）。
    if do_id {
        let mut claimed: Vec<String> = sessions
            .iter()
            .map(|s| s.sid.clone())
            .filter(|s| !s.is_empty())
            .collect();
        // 缓存只活一轮：同一命令模板只执行一次，失败结果同轮复用，下一轮可重试。
        let mut scans: std::collections::HashMap<&'static str, Option<String>> =
            std::collections::HashMap::new();
        for index in 0..sessions.len() {
            if !sessions[index].running || !sessions[index].sid.is_empty() {
                continue;
            }
            let Some(profile) = profile_for(&sessions[index].command) else {
                continue;
            };
            let output = scans
                .entry(profile.id_command)
                .or_insert_with(|| run_agent_command(profile.id_command, root, ""));
            let Some(raw) = output.as_deref() else {
                continue;
            };
            if let Some(sid) = pick_unclaimed(raw, &claimed, sessions[index].created_ms) {
                claimed.push(sid.clone());
                let old = std::mem::replace(&mut sessions[index].sid, sid);
                sid_changes.push((index, old));
                result.sid_changed = true;
            }
        }
    }

    // 只读每个会话自己的标题文件；同一批会话合并成一次 shell 调用。
    if do_title {
        let mut groups: Vec<(&'static str, Vec<String>)> = Vec::new();
        for session in sessions.iter() {
            if !session.running || session.sid.is_empty() {
                continue;
            }
            let Some(profile) = profile_for(&session.command) else {
                continue;
            };
            let Some(command) = profile.title_command else {
                continue;
            };
            match groups.iter_mut().find(|(template, _)| *template == command) {
                Some((_, sids)) => sids.push(session.sid.clone()),
                None => groups.push((command, vec![session.sid.clone()])),
            }
        }
        let mut titles: Vec<(String, String)> = Vec::new();
        for (command, sids) in &groups {
            titles.extend(read_titles(command, root, sids));
        }
        for index in 0..sessions.len() {
            if !sessions[index].running || sessions[index].sid.is_empty() {
                continue;
            }
            let Some((_, text)) = titles
                .iter()
                .find(|(sid, _)| *sid == sessions[index].sid)
            else {
                continue;
            };
            let Some(title) = clean_title(text) else {
                continue;
            };
            if title == sessions[index].title {
                // 文件已经同步到新标题，结束宽限期。
                recent_renames.remove(&sessions[index].key);
                continue;
            }
            // 刚改名的会话在宽限期内跳过旧文件回读；到期后恢复核对。
            if let Some((_pending, until)) = recent_renames.get(&sessions[index].key).cloned() {
                if now < until {
                    continue;
                }
                recent_renames.remove(&sessions[index].key);
            }
            let old = std::mem::replace(&mut sessions[index].title, title);
            title_changes.push((index, old));
        }
    }

    if result.sid_changed || !title_changes.is_empty() {
        if save_sessions(ctx, sessions).is_err() {
            // 保存失败时逆序恢复本轮修改，保留原快照等待下次重试。
            for (index, old_title) in title_changes.into_iter().rev() {
                sessions[index].title = old_title;
            }
            for (index, old_sid) in sid_changes.into_iter().rev() {
                sessions[index].sid = old_sid;
            }
            return SyncResult::default();
        }
        // 标题变化先保存成功，再更新标签和面板。
        for (index, _old_title) in title_changes {
            let key = sessions[index].key.clone();
            let tab_title = session_tab_title(&sessions[index]);
            let _ = host::update_web_tab(
                WEB_TAB_ID,
                &key,
                &WebTabPatch {
                    title: Some(tab_title.clone()),
                    ..Default::default()
                },
            );
            let _ = host::post_tab_message(
                WEB_TAB_ID,
                &key,
                &json!({ "op": "title", "title": tab_title }).to_string(),
            );
            result.title_changed = true;
        }
    }
    result
}

/// 配置图标必须是插件包内的相对 SVG 路径，或 OpenIDEA 支持的 PNG 数据 URI。
fn is_svg_icon_path(path: &str) -> bool {
    let path = path.trim();
    !path.is_empty()
        && path.len() <= 256
        && path.ends_with(".svg")
        && !path.starts_with('/')
        && !path.contains('\\')
        && !path.contains(':')
        && !path.chars().any(char::is_control)
        && path
            .split('/')
            .all(|part| !part.is_empty() && part != "." && part != "..")
}

fn is_png_icon_data(value: &str) -> bool {
    const MAX_DECODED_BYTES: usize = 32 << 10;
    const PNG_BASE64_PREFIX: &str = "iVBORw0KGgo";

    let value = value.trim();
    let Some(payload) = value.strip_prefix("data:image/png;base64,") else {
        return false;
    };
    if payload.is_empty() || payload.len() % 4 != 0 {
        return false;
    }
    let padding = payload
        .bytes()
        .rev()
        .take_while(|byte| *byte == b'=')
        .count();
    if padding > 2 {
        return false;
    }
    let body = &payload[..payload.len() - padding];
    if !body
        .bytes()
        .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'+' | b'/'))
    {
        return false;
    }
    let decoded_len = payload.len() / 4 * 3 - padding;
    decoded_len <= MAX_DECODED_BYTES && payload.starts_with(PNG_BASE64_PREFIX)
}

fn is_valid_icon_value(value: &str) -> bool {
    is_svg_icon_path(value) || is_png_icon_data(value)
}

/// 会话标题：去掉控制字符、限长 40 个字。
fn clean_title(text: &str) -> Option<String> {
    let cleaned: String = text
        .chars()
        .filter(|c| !c.is_control())
        .take(40)
        .collect::<String>()
        .trim()
        .to_owned();
    (!cleaned.is_empty()).then_some(cleaned)
}

fn is_session_id(text: &str) -> bool {
    !text.is_empty()
        && text.len() <= 128
        && text
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
}

/// 智能体用它给项目目录起的名字：把路径分隔符换成 `-`（claude 的 `~/.claude/projects` 就是这么存的）。
fn slugify(root: &str) -> String {
    root.trim_end_matches(['/', '\\'])
        .chars()
        .map(|c| {
            if c == '/' || c == '\\' || c == ':' {
                '-'
            } else {
                c
            }
        })
        .collect()
}

fn new_id() -> String {
    static COUNTER: AtomicU32 = AtomicU32::new(0);
    let n = COUNTER.fetch_add(1, Ordering::Relaxed);
    format!("{:x}{:03x}", now_ms(), n % 4096)
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|elapsed| elapsed.as_millis() as u64)
        .unwrap_or(0)
}

/// 日志时间戳：固定 UTC+8，格式 yyyy-MM-dd hh:mm:ss。
/// wasm 环境没有 chrono/本地时区，用 civil_from_days 算法把 epoch 秒换算成公历。
fn log_timestamp() -> String {
    const OFFSET_SECS: i64 = 8 * 3600;
    let total_secs = (now_ms() / 1000) as i64 + OFFSET_SECS;
    let days = total_secs.div_euclid(86_400);
    let secs_of_day = total_secs.rem_euclid(86_400);

    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = mp + if mp < 10 { 3 } else { -9 };
    let year = y + if m <= 2 { 1 } else { 0 };

    let hour = secs_of_day / 3600;
    let minute = (secs_of_day % 3600) / 60;
    let second = secs_of_day % 60;
    format!("{year:04}-{m:02}-{d:02} {hour:02}:{minute:02}:{second:02}")
}

fn fnv1a(bytes: &[u8]) -> u64 {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for byte in bytes {
        hash ^= u64::from(*byte);
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    hash
}

register_plugin!(AgentPanel, views);

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn args_split_like_a_shell() {
        assert_eq!(parse_args(""), Vec::<String>::new());
        assert_eq!(parse_args("  --flag   "), vec!["--flag"]);
        assert_eq!(
            parse_args("--dangerously-skip-permissions --model opus"),
            vec!["--dangerously-skip-permissions", "--model", "opus"]
        );
        assert_eq!(
            parse_args("--title 'hello world'"),
            vec!["--title", "hello world"]
        );
        assert_eq!(
            parse_args("--title \"a \\\"b\\\"\""),
            vec!["--title", "a \"b\""]
        );
        assert_eq!(parse_args("--path a\\ b"), vec!["--path", "a b"]);
        assert_eq!(parse_args("''"), vec![""]);
    }

    #[test]
    fn broker_session_names_are_stable_and_short() {
        let name = broker_session_name("agent-123");
        assert_eq!(name, broker_session_name("agent-123"));
        assert_ne!(name, broker_session_name("agent-124"));
        assert!(name.starts_with("antlord2-"));
        assert!(name.len() <= 24);
        assert!(name.chars().all(|c| c.is_ascii_alphanumeric() || c == '-'));
    }

    #[test]
    fn buckets_differ_per_project() {
        assert_ne!(bucket_key(Some("/a/b")), bucket_key(Some("/a/c")));
        assert_eq!(bucket_key(Some("/a/b")), bucket_key(Some("/a/b")));
        assert_eq!(bucket_key(None), "sessions:no-project");
    }

    #[test]
    fn project_names_come_from_the_last_segment() {
        assert_eq!(project_name("/Users/me/code/app/"), "app");
        assert_eq!(project_name("C:\\work\\app"), "app");
        assert_eq!(project_name("/"), "");
    }

    #[test]
    fn script_json_cannot_break_out_of_the_script() {
        assert_eq!(
            script_json(r#"{"a":"</script>"}"#),
            r#"{"a":"\u003c/script\u003e"}"#
        );
        assert_eq!(script_json("a&b"), "a\\u0026b");
    }

    #[test]
    fn ids_are_unique_within_a_millisecond() {
        assert_ne!(new_id(), new_id());
    }

    #[test]
    fn resume_templates_fill_in_the_session_id() {
        let sid = "c68879ad-ab3f-426c-9a30-66692681e1e3";
        assert_eq!(
            with_id("--resume {id}", sid),
            vec!["--resume".to_string(), sid.to_string()]
        );
        assert_eq!(
            with_id("--dangerously-skip-permissions --resume {id}", sid),
            vec![
                "--dangerously-skip-permissions".to_string(),
                "--resume".to_string(),
                sid.to_string()
            ]
        );
        assert_eq!(
            with_id("--session-id={id}", "abc"),
            vec!["--session-id=abc".to_string()]
        );
        assert_eq!(with_id("", "abc"), Vec::<String>::new());
        // 没有 id 时只留参数本身，交给 CLI 自己弹选择器。
        assert_eq!(with_id("--resume {id}", ""), vec!["--resume".to_string()]);
    }

    #[test]
    fn project_paths_become_agent_storage_slugs() {
        assert_eq!(
            slugify("/Users/chenzhiwei/work/gitcode/openidea-plugin"),
            "-Users-chenzhiwei-work-gitcode-openidea-plugin"
        );
        assert_eq!(slugify("/a/b/"), "-a-b");
        assert_eq!(slugify("C:\\work\\app"), "C--work-app");
    }

    #[test]
    fn agents_are_recognized_by_their_command() {
        let claude = profile_for("claude").expect("claude");
        assert_eq!(claude.resume_args, "--resume {id}");
        assert!(claude.id_command.contains("~/.claude/projects/{slug}"));
        // 绝对路径、大小写、Windows 后缀都能认出来。
        assert!(profile_for("/Users/me/.nvm/bin/claude").is_some());
        assert!(profile_for("Claude").is_some());
        assert!(profile_for("claude.cmd").is_some());
        assert_eq!(profile_for("codebuddy").unwrap().resume_args, "-r {id}");
        assert!(
            profile_for("codex")
                .unwrap()
                .id_command
                .contains("~/.codex/sessions")
        );
        assert_eq!(profile_for("mcode").unwrap().resume_args, "--session {id}");
        assert!(profile_for("my-own-agent").is_none());
    }

    #[test]
    fn session_ids_pick_the_newest_unclaimed_one() {
        // 行格式：<修改时间秒> <会话 id>，最新在前。
        let out = "2000 id-new\n1500 id-mid\n1000 id-old\n";
        let created = 1_400_000; // 只接受修改时间 >= 1400 秒的文件
        assert_eq!(
            pick_unclaimed(out, &[], created),
            Some("id-new".to_string())
        );
        assert_eq!(
            pick_unclaimed(out, &["id-new".to_string()], created),
            Some("id-mid".to_string())
        );
        // 全部被占用，或剩下的都比会话创建时间早（旧会话文件）→ 不绑定。
        assert_eq!(
            pick_unclaimed(out, &["id-new".to_string(), "id-mid".to_string()], created),
            None
        );
        assert_eq!(
            pick_unclaimed(out, &[], 1_600_000),
            Some("id-new".to_string())
        );
        // 非法行、空行被跳过。
        assert_eq!(
            pick_unclaimed(
                "  \nnot-a-line\n1999 not an id\n2001 id-ok \n",
                &[],
                created
            ),
            Some("id-ok".to_string())
        );
    }

    #[test]
    fn svg_icon_paths_must_be_relative_package_assets() {
        assert!(is_svg_icon_path("icons/claude.svg"));
        assert!(is_svg_icon_path("web/icons/codex.svg"));
        assert!(!is_svg_icon_path("../claude.svg"));
        assert!(!is_svg_icon_path("/tmp/claude.svg"));
        assert!(!is_svg_icon_path("https://example.com/claude.svg"));
        assert!(!is_svg_icon_path("icons/claude.png"));
    }

    #[test]
    fn png_icon_data_matches_openidea_limits() {
        let png = "data:image/png;base64,iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR4nGP4z8DwHwAFAAH/iZk9HQAAAABJRU5ErkJggg==";
        assert!(is_png_icon_data(png));
        assert!(is_valid_icon_value(png));
        assert!(!is_png_icon_data("data:image/png;base64,AAAA"));
        assert!(!is_png_icon_data("data:image/png;base64,iVBORw0KGgo=AAA"));

        let oversized = format!("data:image/png;base64,iVBORw0KGgo{}", "A".repeat(43_689));
        assert!(!is_png_icon_data(&oversized));
    }

    #[test]
    fn titles_are_cleaned_before_saving() {
        assert_eq!(clean_title("  登录重构 "), Some("登录重构".to_string()));
        assert_eq!(clean_title("a\u{7}b\nc"), Some("abc".to_string()));
        assert_eq!(clean_title("   "), None);
        assert_eq!(clean_title(&"x".repeat(60)).unwrap().chars().count(), 40);
    }

    #[test]
    fn short_ids_differ_for_sessions_created_close_together() {
        // 同一天连续创建的两条会话，时间戳前缀相同。
        let a = short_id("1a27758b9fb000");
        let b = short_id("1a277593a5d000");
        assert_eq!(a.len(), 4);
        assert_ne!(a, b);
        // 稳定：同一个 id 永远同一个短号。
        assert_eq!(a, short_id("1a27758b9fb000"));
    }

    #[test]
    fn session_ids_are_validated() {
        assert!(is_session_id("c68879ad-ab3f-426c-9a30-66692681e1e3"));
        assert!(is_session_id("abc_123"));
        assert!(!is_session_id(""));
        assert!(!is_session_id("has space"));
        assert!(!is_session_id("has/slash"));
    }

    #[test]
    fn quick_commands_are_trimmed_and_validated() {
        let list: Vec<Value> = serde_json::from_str(
            r#"[
                {"name":" 提交 ","content":" git commit -m 'fix' ","enabled":true},
                {"name":"","content":"   "},
                {"name":"停用","content":"ls","enabled":false}
            ]"#,
        )
        .unwrap();
        let commands = parse_quick_commands(&list).unwrap();
        // 全空的条目直接丢掉，其余去掉首尾空白。
        assert_eq!(commands.len(), 2);
        assert_eq!(commands[0].name, "提交");
        assert_eq!(commands[0].content, "git commit -m 'fix'");
        assert!(commands[0].enabled);
        assert!(!commands[0].id.is_empty());
        assert!(!commands[1].enabled);

        let missing_name: Vec<Value> =
            serde_json::from_str(r#"[{"name":"","content":"ls"}]"#).unwrap();
        assert!(parse_quick_commands(&missing_name).is_err());
        let missing_content: Vec<Value> =
            serde_json::from_str(r#"[{"name":"a","content":"  "}]"#).unwrap();
        assert!(parse_quick_commands(&missing_content).is_err());
        let duplicate: Vec<Value> =
            serde_json::from_str(r#"[{"name":"a","content":"1"},{"name":"a","content":"2"}]"#)
                .unwrap();
        assert!(parse_quick_commands(&duplicate).is_err());
    }

    #[test]
    fn quick_commands_default_to_enabled() {
        // 老配置里没有 enabled 字段时按启用处理。
        let command: QuickCommand =
            serde_json::from_str(r#"{"id":"q1","name":"a","content":"ls"}"#).unwrap();
        assert!(command.enabled);
        assert!(default_enabled());
    }

    #[test]
    fn pasted_images_are_recognized_by_their_header() {
        assert_eq!(
            image_extension(&[0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A]),
            Some("png")
        );
        assert_eq!(image_extension(&[0xFF, 0xD8, 0xFF, 0xE0]), Some("jpg"));
        assert_eq!(image_extension(b"GIF89a\x01\x00"), Some("gif"));
        assert_eq!(image_extension(b"RIFF____WEBPVP8 "), Some("webp"));
        // 不是图片、太短、空数据都不认。
        assert_eq!(image_extension(b"hello world"), None);
        assert_eq!(image_extension(b"RIFF"), None);
        assert_eq!(image_extension(&[]), None);
    }

    #[test]
    fn clipboard_paths_parse_one_per_line_and_unwrap_file_uris() {
        // macOS / Windows：一行一个绝对路径，空行和 CRLF 被清理。
        assert_eq!(
            parse_clipboard_paths(" /tmp/a.txt \r\n\n/tmp/b c.txt\n"),
            vec!["/tmp/a.txt".to_owned(), "/tmp/b c.txt".to_owned()]
        );
        // Linux 的 text/uri-list：file:// URI 需要解码。
        assert_eq!(
            parse_clipboard_paths("file:///home/me/a%20b.txt\r\nfile://localhost/tmp/c.txt\r\n"),
            vec!["/home/me/a b.txt".to_owned(), "/tmp/c.txt".to_owned()]
        );
        // 重复项只留一个，空输出就是没有文件。
        assert_eq!(
            parse_clipboard_paths("/tmp/a.txt\n/tmp/a.txt\n"),
            vec!["/tmp/a.txt".to_owned()]
        );
        assert!(parse_clipboard_paths("").is_empty());
        assert!(parse_clipboard_paths("  \n\n").is_empty());
    }

    #[test]
    fn base64_decoding_matches_the_standard_alphabet() {
        assert_eq!(decode_base64("aGVsbG8="), Some(b"hello".to_vec()));
        // 换行和空白被忽略。
        assert_eq!(decode_base64("aGVs\nbG8h"), Some(b"hello!".to_vec()));
        assert_eq!(decode_base64(""), Some(Vec::new()));
        // 非法字符直接判错，不做静默丢弃。
        assert_eq!(decode_base64("aGV*bG8="), None);
    }

    #[test]
    fn quick_ids_are_read_from_json_lists() {
        let value: Value = serde_json::from_str(r#"["q1","q2",3]"#).unwrap();
        assert_eq!(string_list(&value), vec!["q1".to_owned(), "q2".to_owned()]);
        assert!(string_list(&Value::Null).is_empty());
    }
}

/// 端到端的宿主交互：用 SDK 的模拟宿主跑真实的命令、终端与会话状态。
#[cfg(test)]
mod host_tests {
    use super::*;
    use openidea_plugin::mock::MockHost;
    use openidea_plugin::views::Views;

    const CLAUDE_AGENT: &str = r#"[{"id":"a1","name":"Claude Code","command":"claude","args":"--dangerously-skip-permissions","icon":"icons/claude.svg"}]"#;

    fn config(mock: &MockHost) {
        host::storage::set(AGENTS_KEY, CLAUDE_AGENT).unwrap();
        mock.answer_next_prompt(Some(&["a1"]));
    }

    fn stored_sessions(mock: &MockHost) -> Vec<Session> {
        let raw = mock
            .storage()
            .get(&bucket_key(Some("/project")))
            .cloned()
            .unwrap_or_default();
        serde_json::from_str(&raw).unwrap_or_default()
    }

    fn session_stub(
        id: &str,
        title: &str,
        key: &str,
        created_ms: u64,
        used_ms: u64,
        running: bool,
    ) -> Session {
        Session {
            id: id.to_owned(),
            project_root: String::new(),
            title: title.to_owned(),
            agent: "Claude Code".to_owned(),
            icon: "icons/claude.svg".to_owned(),
            command: "claude".to_owned(),
            args: "--dangerously-skip-permissions".to_owned(),
            created_ms,
            used_ms,
            running,
            task_done: false,
            needs_action: false,
            key: key.to_owned(),
            op: String::new(),
            sid: format!("sid-{id}"),
        }
    }

    #[test]
    fn the_plus_button_opens_one主体_web_tab_per_session() {
        let mock = MockHost::install().with_capabilities(&["storage", "project.read"]);
        config(&mock);
        let ctx = mock.invocation();
        let mut panel = AgentPanel::default();
        panel.run_command("new", &ctx, None).unwrap();
        let sessions = stored_sessions(&mock);
        assert_eq!(sessions.len(), 1);
        assert!(sessions[0].running);
        assert_eq!(sessions[0].icon, "icons/claude.svg");
        let tabs = mock.web_tabs();
        assert_eq!(tabs.len(), 1);
        let tab = tabs
            .get(&(WEB_TAB_ID.to_owned(), sessions[0].key.clone()))
            .unwrap();
        let params: TerminalTabParams =
            serde_json::from_str(tab.params.as_deref().unwrap()).unwrap();
        assert_eq!(params.program, "claude");
        assert_eq!(params.args, vec!["--dangerously-skip-permissions"]);
        assert_eq!(params.broker_id, broker_session_name(&sessions[0].key));
        assert!(params.broker_id.starts_with("antlord2-"));
        assert!(params.broker_script.ends_with("pty-broker.py"));
        assert_eq!(tab.title, "新会话");
        assert_eq!(tab.icon.as_deref(), Some("icons/claude.svg"));
        assert!(tab.focus);
        assert_eq!(tab.placement, TabPlacement::Active);
    }

    #[test]
    fn opening_a_session_schedules_a_second_focus_after_the_tab_is_ready() {
        let mock = MockHost::install().with_capabilities(&["storage", "project.read"]);
        let ctx = mock.invocation();
        let mut panel = AgentPanel::default();
        panel
            .launch(
                &Agent {
                    id: "a1".to_owned(),
                    name: "Claude Code".to_owned(),
                    command: "claude".to_owned(),
                    args: String::new(),
                    icon: String::new(),
                    notify_pattern: String::new(),
                    action_pattern: String::new(),
                },
                &ctx,
            )
            .unwrap();
        let session = stored_sessions(&mock)[0].clone();
        assert!(mock.timers().contains_key(FOCUS_TIMER));
        assert!(mock.tab_messages().iter().any(|(tab, key, text)| {
            tab == WEB_TAB_ID && key == &session.key && text.contains(r#""op":"focus""#)
        }));

        // 定时器再次通过 open_web_tab 聚焦同一个 key，页面不需要用户点击终端。
        panel.handle_events(&[Event::Timer(FOCUS_TIMER.to_owned())], &ctx);
        assert!(
            mock.web_tabs()
                .contains_key(&(WEB_TAB_ID.to_owned(), session.key))
        );
    }

    #[test]
    fn a_live_running_terminal_clears_probe_without_restarting() {
        let mock = MockHost::install().with_capabilities(&["storage", "project.read"]);
        let ctx = mock.invocation();
        let mut panel = AgentPanel::default();
        panel
            .launch(
                &Agent {
                    id: "a1".to_owned(),
                    name: "Claude Code".to_owned(),
                    command: "claude".to_owned(),
                    args: String::new(),
                    icon: String::new(),
                    notify_pattern: String::new(),
                    action_pattern: String::new(),
                },
                &ctx,
            )
            .unwrap();
        let session = stored_sessions(&mock)[0].clone();
        panel.focus_session(&session.id, &ctx).unwrap();
        assert!(mock.timers().contains_key(PROBE_TIMER));

        panel
            .handle(
                WEB_TAB_ID,
                ViewEvent::from_tab_message(
                    session.key.clone(),
                    json!({ "op": "terminal-pong" }).to_string(),
                ),
                &ctx,
            )
            .unwrap();
        // 活着的终端只清掉探测定时器，不会被标成停止或重新启动。
        assert!(!mock.timers().contains_key(PROBE_TIMER));
        assert!(stored_sessions(&mock)[0].running);
        assert_eq!(mock.web_tabs().len(), 1);
    }

    #[test]
    fn a_reloaded_terminal_bootstraps_with_the_original_session_id() {
        let mock = MockHost::install().with_capabilities(&["storage", "project.read"]);
        let ctx = mock.invocation();
        let mut panel = AgentPanel::default();
        panel
            .launch(
                &Agent {
                    id: "a1".to_owned(),
                    name: "Claude Code".to_owned(),
                    command: "claude".to_owned(),
                    args: "--dangerously-skip-permissions".to_owned(),
                    icon: String::new(),
                    notify_pattern: String::new(),
                    action_pattern: String::new(),
                },
                &ctx,
            )
            .unwrap();
        let mut session = stored_sessions(&mock)[0].clone();
        session.sid = "session-123".to_owned();
        save_sessions(&ctx, &[session.clone()]).unwrap();

        // 页面迁移到另一个窗口后重新挂载，请求插件重新给出启动参数。
        panel
            .handle(
                WEB_TAB_ID,
                ViewEvent::from_tab_message(
                    session.key.clone(),
                    json!({
                        "op": "terminal-bootstrap",
                        "program": "claude",
                        "args": ["--dangerously-skip-permissions"]
                    })
                    .to_string(),
                ),
                &ctx,
            )
            .unwrap();

        let launch = mock
            .tab_messages()
            .iter()
            .rev()
            .find_map(|(_, key, text)| {
                (key == &session.key)
                    .then(|| serde_json::from_str::<Value>(text).ok())
                    .flatten()
            })
            .expect("terminal-launch reply");
        assert_eq!(launch["op"], "terminal-launch");
        assert_eq!(launch["program"], "claude");
        assert_eq!(launch["args"], json!(["--resume", "session-123"]));
        assert_eq!(launch["broker_id"], broker_session_name(&session.key));
        assert!(
            launch["broker_script"]
                .as_str()
                .unwrap_or_default()
                .ends_with("pty-broker.py")
        );
    }

    #[test]
    fn closing_a_terminal_tab_stops_its_broker_session() {
        let mock =
            MockHost::install().with_capabilities(&["storage", "project.read", "process:zsh"]);
        mock.on_process("zsh", |_args, _stdin| {
            Ok(openidea_plugin::ProcessOutput {
                status: Some(0),
                stdout: String::new(),
                stderr: String::new(),
            })
        });
        config(&mock);
        let ctx = mock.invocation();
        let mut panel = AgentPanel::default();
        panel
            .launch(
                &Agent {
                    id: "a1".to_owned(),
                    name: "Claude Code".to_owned(),
                    command: "claude".to_owned(),
                    args: String::new(),
                    icon: String::new(),
                    notify_pattern: String::new(),
                    action_pattern: String::new(),
                },
                &ctx,
            )
            .unwrap();
        let session = stored_sessions(&mock)[0].clone();
        panel
            .handle(
                WEB_TAB_ID,
                ViewEvent::from_tab_closed(session.key.clone()),
                &ctx,
            )
            .unwrap();
        // 关闭后先延迟清理，避免拖动/探活重开时误杀代理里的智能体。
        assert!(mock.timers().contains_key(BROKER_QUIT_TIMER));
        assert!(
            mock.process_runs().iter().all(|run| !run
                .args
                .iter()
                .any(|arg| arg.contains("pty-broker.py stop"))),
            "runs: {:?}",
            mock.process_runs()
        );
        panel.handle_events(&[Event::Timer(BROKER_QUIT_TIMER.to_owned())], &ctx);
        let name = broker_session_name(&session.key);
        assert!(mock.process_runs().iter().any(|run| {
            run.program == "zsh"
                && run.args.len() == 2
                && run.args[0] == "-c"
                && run.args[1].contains("pty-broker.py stop")
                && run.args[1].contains(&name)
        }));
    }

    #[test]
    fn a_reattached_terminal_cancels_the_pending_broker_cleanup() {
        let mock =
            MockHost::install().with_capabilities(&["storage", "project.read", "process:zsh"]);
        let ctx = mock.invocation();
        let mut panel = AgentPanel::default();
        panel
            .launch(
                &Agent {
                    id: "a1".to_owned(),
                    name: "Claude Code".to_owned(),
                    command: "claude".to_owned(),
                    args: String::new(),
                    icon: String::new(),
                    notify_pattern: String::new(),
                    action_pattern: String::new(),
                },
                &ctx,
            )
            .unwrap();
        let session = stored_sessions(&mock)[0].clone();
        panel
            .handle(
                WEB_TAB_ID,
                ViewEvent::from_tab_closed(session.key.clone()),
                &ctx,
            )
            .unwrap();
        assert!(mock.timers().contains_key(BROKER_QUIT_TIMER));
        panel
            .handle(
                WEB_TAB_ID,
                ViewEvent::from_tab_message(
                    session.key.clone(),
                    json!({ "op": "terminal-bootstrap", "program": "claude", "args": [] })
                        .to_string(),
                ),
                &ctx,
            )
            .unwrap();
        panel.handle_events(&[Event::Timer(BROKER_QUIT_TIMER.to_owned())], &ctx);
        assert!(
            mock.process_runs().iter().all(|run| !run
                .args
                .iter()
                .any(|arg| arg.contains("pty-broker.py stop"))),
            "runs: {:?}",
            mock.process_runs()
        );
    }

    #[test]
    fn an_unresponsive_running_terminal_restarts_with_its_resume_session() {
        let mock = MockHost::install().with_capabilities(&["storage", "project.read"]);
        let ctx = mock.invocation();
        let mut panel = AgentPanel::default();
        panel
            .launch(
                &Agent {
                    id: "a1".to_owned(),
                    name: "Claude Code".to_owned(),
                    command: "claude".to_owned(),
                    args: "--dangerously-skip-permissions".to_owned(),
                    icon: String::new(),
                    notify_pattern: String::new(),
                    action_pattern: String::new(),
                },
                &ctx,
            )
            .unwrap();
        let mut session = stored_sessions(&mock)[0].clone();
        session.sid = "session-123".to_owned();
        save_sessions(&ctx, &[session.clone()]).unwrap();
        panel.focus_session(&session.id, &ctx).unwrap();
        assert!(mock.timers().contains_key(PROBE_TIMER));

        // 没有 pong：认为系统只留下了会话记录，关闭残留 key 并按停止会话恢复。
        panel.handle_events(&[Event::Timer(PROBE_TIMER.to_owned())], &ctx);
        let after = stored_sessions(&mock);
        assert!(after[0].running);
        let tabs = mock.web_tabs();
        let tab = tabs
            .get(&(WEB_TAB_ID.to_owned(), session.key.clone()))
            .unwrap();
        let params: TerminalTabParams =
            serde_json::from_str(tab.params.as_deref().unwrap()).unwrap();
        assert_eq!(params.args, vec!["--resume", "session-123"]);
    }

    #[test]
    fn activating_a_running_session_reuses_the_same_tab_and_key() {
        let mock = MockHost::install().with_capabilities(&["storage", "project.read"]);
        config(&mock);
        let ctx = mock.invocation();
        let mut panel = AgentPanel::default();
        panel.run_command("new", &ctx, None).unwrap();
        let session = stored_sessions(&mock)[0].clone();
        panel
            .handle(VIEW, ViewEvent::Message(activate(&session.id)), &ctx)
            .unwrap();
        assert_eq!(stored_sessions(&mock).len(), 1);
        assert_eq!(mock.web_tabs().len(), 1);
    }

    #[test]
    fn multiple_sessions_have_isolated_web_tabs() {
        let mock = MockHost::install().with_capabilities(&["storage", "project.read"]);
        config(&mock);
        mock.answer_next_prompt(Some(&["a1"]));
        let ctx = mock.invocation();
        let mut panel = AgentPanel::default();
        panel.run_command("new", &ctx, None).unwrap();
        panel.run_command("new", &ctx, None).unwrap();
        let sessions = stored_sessions(&mock);
        assert_eq!(sessions.len(), 2);
        assert_eq!(mock.web_tabs().len(), 2);
        assert_ne!(sessions[0].key, sessions[1].key);
    }

    #[test]
    fn closing_one_session_closes_its_tab_immediately_without_a_timer() {
        let mock = MockHost::install().with_capabilities(&["storage", "project.read"]);
        config(&mock);
        let ctx = mock.invocation();
        let mut panel = AgentPanel::default();
        panel.run_command("new", &ctx, None).unwrap();
        let session = stored_sessions(&mock)[0].clone();
        mock.answer_next_prompt(Some(&["ok"]));
        panel
            .handle(VIEW, ViewEvent::Message(remove_json(&session.id)), &ctx)
            .unwrap();
        assert!(stored_sessions(&mock).is_empty());
        assert!(
            mock.closed_web_tabs()
                .contains(&(WEB_TAB_ID.to_owned(), session.key))
        );
        assert!(mock.timers().keys().all(|id| id.starts_with(WATCH_TIMER_PREFIX)));
    }

    #[test]
    fn closing_a_stopped_session_also_closes_its_tab() {
        let mock = MockHost::install().with_capabilities(&["storage", "project.read"]);
        config(&mock);
        let ctx = mock.invocation();
        let mut panel = AgentPanel::default();
        panel
            .handle(
                PICKER,
                ViewEvent::Message(json!({ "op": "select", "id": "a1" }).to_string()),
                &ctx,
            )
            .unwrap();
        let session = stored_sessions(&mock)[0].clone();
        panel
            .handle(
                WEB_TAB_ID,
                ViewEvent::from_tab_message(
                    session.key.clone(),
                    json!({ "op": "session-exit", "exitCode": 0 }).to_string(),
                ),
                &ctx,
            )
            .unwrap();
        assert!(!stored_sessions(&mock)[0].running);

        mock.answer_next_prompt(Some(&["ok"]));
        panel
            .handle(VIEW, ViewEvent::Message(remove_json(&session.id)), &ctx)
            .unwrap();

        assert!(stored_sessions(&mock).is_empty());
        assert!(
            mock.closed_web_tabs()
                .contains(&(WEB_TAB_ID.to_owned(), session.key.clone()))
        );
        assert!(mock.tab_messages().iter().any(|(tab, key, text)| {
            tab == WEB_TAB_ID && key == &session.key && text.contains("\"shutdown\"")
        }));
    }

    #[test]
    fn batch_close_closes_all_tabs_without_waiting_for_the_previous_one() {
        let mock = MockHost::install().with_capabilities(&["storage", "project.read"]);
        config(&mock);
        mock.answer_next_prompt(Some(&["a1"]));
        let ctx = mock.invocation();
        let mut panel = AgentPanel::default();
        panel.run_command("new", &ctx, None).unwrap();
        panel.run_command("new", &ctx, None).unwrap();
        let sessions = stored_sessions(&mock);
        mock.answer_next_prompt(Some(&["ok"]));
        panel.handle(VIEW, ViewEvent::Message(json!({
            "op": "removeMany", "ids": sessions.iter().map(|s| s.id.clone()).collect::<Vec<_>>()
        }).to_string()), &ctx).unwrap();
        assert!(stored_sessions(&mock).is_empty());
        assert_eq!(mock.closed_web_tabs().len(), 2);
        assert!(mock.timers().keys().all(|id| id.starts_with(WATCH_TIMER_PREFIX)));
    }

    #[test]
    fn closing_a_tab_marks_only_that_session_stopped() {
        let mock = MockHost::install().with_capabilities(&["storage", "project.read"]);
        config(&mock);
        mock.answer_next_prompt(Some(&["a1"]));
        let ctx = mock.invocation();
        let mut panel = AgentPanel::default();
        panel.run_command("new", &ctx, None).unwrap();
        panel.run_command("new", &ctx, None).unwrap();
        let sessions = stored_sessions(&mock);
        panel
            .handle(
                WEB_TAB_ID,
                ViewEvent::from_tab_closed(sessions[0].key.clone()),
                &ctx,
            )
            .unwrap();
        let after = stored_sessions(&mock);
        assert!(
            !after
                .iter()
                .find(|s| s.id == sessions[0].id)
                .unwrap()
                .running
        );
        assert!(
            after
                .iter()
                .find(|s| s.id == sessions[1].id)
                .unwrap()
                .running
        );
    }

    #[test]
    fn a_web_tab_exit_message_marks_the_session_stopped() {
        let mock = MockHost::install().with_capabilities(&["storage", "project.read"]);
        config(&mock);
        let ctx = mock.invocation();
        let mut panel = AgentPanel::default();
        panel.run_command("new", &ctx, None).unwrap();
        let session = stored_sessions(&mock)[0].clone();
        panel
            .handle(
                WEB_TAB_ID,
                ViewEvent::from_tab_message(
                    session.key,
                    json!({ "op": "session-exit", "exitCode": 0 }).to_string(),
                ),
                &ctx,
            )
            .unwrap();
        assert!(!stored_sessions(&mock)[0].running);
    }

    #[test]
    fn uploaded_png_is_sent_as_web_tab_icon_data() {
        let mock = MockHost::install().with_capabilities(&["storage", "project.read"]);
        let png = "data:image/png;base64,iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR4nGP4z8DwHwAFAAH/iZk9HQAAAABJRU5ErkJggg==";
        open_agent_terminal("agent-png", "PNG", "claude", &[], png, "", "").unwrap();
        let tab = mock
            .web_tabs()
            .get(&(WEB_TAB_ID.to_owned(), "agent-png".to_owned()))
            .cloned()
            .unwrap();
        assert!(tab.icon.is_none());
        assert_eq!(tab.icon_data.as_deref(), Some(png));
    }

    #[test]
    fn reopening_a_closed_tab_uses_the_original_session_id() {
        let mock = MockHost::install().with_capabilities(&["storage", "project.read"]);
        config(&mock);
        let ctx = mock.invocation();
        let mut panel = AgentPanel::default();
        panel.run_command("new", &ctx, None).unwrap();

        let mut session = stored_sessions(&mock)[0].clone();
        session.sid = "session-123".to_owned();
        save_sessions(&ctx, &[session.clone()]).unwrap();
        panel
            .handle(
                WEB_TAB_ID,
                ViewEvent::from_tab_closed(session.key.clone()),
                &ctx,
            )
            .unwrap();
        assert!(!stored_sessions(&mock)[0].running);

        panel
            .handle(VIEW, ViewEvent::Message(activate(&session.id)), &ctx)
            .unwrap();
        let tab = mock
            .web_tabs()
            .get(&(WEB_TAB_ID.to_owned(), session.key.clone()))
            .cloned()
            .unwrap();
        let params: TerminalTabParams =
            serde_json::from_str(tab.params.as_deref().unwrap()).unwrap();
        assert_eq!(params.args, vec!["--resume", "session-123"]);
        assert!(stored_sessions(&mock)[0].running);
    }

    #[test]
    fn renaming_a_running_session_posts_input_to_its_tab() {
        let mock = MockHost::install().with_capabilities(&["storage", "project.read"]);
        config(&mock);
        let ctx = mock.invocation();
        let mut panel = AgentPanel::default();
        panel.run_command("new", &ctx, None).unwrap();
        let session = stored_sessions(&mock)[0].clone();
        panel
            .handle(
                VIEW,
                ViewEvent::Message(
                    json!({
                        "op": "rename", "id": session.id, "title": "登录重构"
                    })
                    .to_string(),
                ),
                &ctx,
            )
            .unwrap();
        assert!(mock.tab_messages().iter().any(|(tab, key, text)| {
            tab == WEB_TAB_ID && key == &session.key && text.contains("/rename 登录重构")
        }));
        assert_eq!(
            mock.web_tabs()
                .get(&(WEB_TAB_ID.to_owned(), session.key))
                .unwrap()
                .title,
            "登录重构"
        );
    }

    #[test]
    fn the_web_tab_params_can_start_without_process_grants() {
        let mock = MockHost::install().with_capabilities(&["storage", "project.read"]);
        config(&mock);
        let ctx = mock.invocation();
        let mut panel = AgentPanel::default();
        panel.run_command("new", &ctx, None).unwrap();
        assert_eq!(mock.web_tabs().len(), 1);
        assert!(stored_sessions(&mock)[0].running);
    }

    #[test]
    fn the_dialog_saves_agents_and_reports_errors() {
        let mock = MockHost::install().with_capabilities(&["storage", "project.read"]);
        let ctx = mock.invocation();
        let mut panel = AgentPanel::default();
        panel
            .handle(
                DIALOG,
                ViewEvent::Message(
                    json!({ "op": "save", "agents": [
                        { "id": "", "name": " Codex ", "command": "codex", "args": "--model gpt-5", "icon": "icons/codex.svg" }
                    ]})
                    .to_string(),
                ),
                &ctx,
            )
            .unwrap();
        let saved: Vec<Agent> = serde_json::from_str(&mock.storage()[AGENTS_KEY]).unwrap();
        assert_eq!(saved[0].name, "Codex");
        assert_eq!(saved[0].icon, "icons/codex.svg");
        assert!(mock.refreshed_views().contains(&VIEW.to_owned()));
    }

    const QUICK_COMMANDS: &str = r#"[
        {"id":"q1","name":"提交","content":"git commit -m fix","enabled":true},
        {"id":"q2","name":"停用","content":"ls -la","enabled":false}
    ]"#;

    #[test]
    fn the_dialog_saves_quick_commands_next_to_agents() {
        let mock = MockHost::install().with_capabilities(&["storage", "project.read"]);
        let ctx = mock.invocation();
        let mut panel = AgentPanel::default();
        panel
            .handle(
                DIALOG,
                ViewEvent::Message(
                    json!({
                        "op": "save",
                        "agents": [
                            { "id": "a1", "name": "Claude Code", "command": "claude", "args": "", "icon": "" }
                        ],
                        "quick": [
                            { "id": "", "name": " 提交 ", "content": "git commit -m fix", "enabled": true }
                        ]
                    })
                    .to_string(),
                ),
                &ctx,
            )
            .unwrap();
        let quick: Vec<QuickCommand> = serde_json::from_str(&mock.storage()[QUICK_KEY]).unwrap();
        assert_eq!(quick.len(), 1);
        assert_eq!(quick[0].name, "提交");
        assert_eq!(quick[0].content, "git commit -m fix");
        assert!(quick[0].enabled);
        assert!(mock.refreshed_views().contains(&VIEW.to_owned()));
    }

    #[test]
    fn the_dialog_keeps_quick_commands_when_only_agents_are_saved() {
        let mock = MockHost::install().with_capabilities(&["storage", "project.read"]);
        host::storage::set(QUICK_KEY, QUICK_COMMANDS).unwrap();
        let ctx = mock.invocation();
        let mut panel = AgentPanel::default();
        panel
            .handle(
                DIALOG,
                ViewEvent::Message(
                    json!({ "op": "save", "agents": [
                        { "id": "", "name": "Codex", "command": "codex", "args": "", "icon": "" }
                    ]})
                    .to_string(),
                ),
                &ctx,
            )
            .unwrap();
        let quick: Vec<QuickCommand> = serde_json::from_str(&mock.storage()[QUICK_KEY]).unwrap();
        assert_eq!(quick.len(), 2);
        assert_eq!(quick[0].id, "q1");
    }

    #[test]
    fn the_terminal_tab_only_carries_enabled_quick_commands() {
        let mock = MockHost::install().with_capabilities(&["storage", "project.read"]);
        config(&mock);
        host::storage::set(QUICK_KEY, QUICK_COMMANDS).unwrap();
        let ctx = mock.invocation();
        let mut panel = AgentPanel::default();
        panel
            .handle(
                PICKER,
                ViewEvent::Message(json!({ "op": "select", "id": "a1" }).to_string()),
                &ctx,
            )
            .unwrap();
        let session = stored_sessions(&mock)[0].clone();
        let tab = mock
            .web_tabs()
            .get(&(WEB_TAB_ID.to_owned(), session.key.clone()))
            .cloned()
            .unwrap();
        let params: TerminalTabParams =
            serde_json::from_str(tab.params.as_deref().unwrap()).unwrap();
        // 停用的指令不会发到终端页面。
        assert_eq!(params.quick.len(), 1);
        assert_eq!(params.quick[0].id, "q1");
    }

    #[test]
    fn the_terminal_can_reload_and_reorder_quick_commands() {
        let mock = MockHost::install().with_capabilities(&["storage", "project.read"]);
        config(&mock);
        host::storage::set(QUICK_KEY, QUICK_COMMANDS).unwrap();
        let ctx = mock.invocation();
        let mut panel = AgentPanel::default();
        panel
            .handle(
                PICKER,
                ViewEvent::Message(json!({ "op": "select", "id": "a1" }).to_string()),
                &ctx,
            )
            .unwrap();
        let session = stored_sessions(&mock)[0].clone();

        // 页面打开时拉一次：只推启用中的指令，并且带内容。
        panel
            .handle(
                WEB_TAB_ID,
                ViewEvent::from_tab_message(
                    session.key.clone(),
                    json!({ "op": "quick-load" }).to_string(),
                ),
                &ctx,
            )
            .unwrap();
        assert!(mock.tab_messages().iter().any(|(tab, key, text)| {
            tab == WEB_TAB_ID
                && key == &session.key
                && text.contains("quick-commands")
                && text.contains("git commit -m fix")
                && !text.contains("ls -la")
        }));

        // 拖动排序：按页面给的顺序保存（停用的那条也在配置里保留）。
        panel
            .handle(
                WEB_TAB_ID,
                ViewEvent::from_tab_message(
                    session.key.clone(),
                    json!({ "op": "quick-reorder", "ids": ["q2", "q1"] }).to_string(),
                ),
                &ctx,
            )
            .unwrap();
        let saved: Vec<QuickCommand> = serde_json::from_str(&mock.storage()[QUICK_KEY]).unwrap();
        assert_eq!(
            saved
                .iter()
                .map(|command| command.id.as_str())
                .collect::<Vec<_>>(),
            vec!["q2", "q1"]
        );
    }

    const PNG_BASE64: &str = "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR4nGP4z8DwHwAFAAH/iZk9HQAAAABJRU5ErkJggg==";

    #[test]
    fn global_search_shortcut_runs_the_ide_find_in_files_action() {
        let mock =
            MockHost::install().with_capabilities(&["storage", "project.read", "ide.commands"]);
        config(&mock);
        let ctx = mock.invocation();
        let mut panel = AgentPanel::default();
        panel
            .handle(
                PICKER,
                ViewEvent::Message(json!({ "op": "select", "id": "a1" }).to_string()),
                &ctx,
            )
            .unwrap();
        let session = stored_sessions(&mock)[0].clone();
        let calls = std::rc::Rc::new(std::cell::RefCell::new(Vec::new()));
        let seen = calls.clone();
        mock.on_command("find.inPath", move |arg| {
            seen.borrow_mut().push(arg.map(str::to_owned));
            Ok(None)
        });

        panel
            .handle(
                WEB_TAB_ID,
                ViewEvent::from_tab_message(
                    session.key.clone(),
                    json!({ "op": "global-search" }).to_string(),
                ),
                &ctx,
            )
            .unwrap();

        assert_eq!(*calls.borrow(), vec![None]);
    }

    #[test]
    fn global_search_without_ide_commands_permission_tells_the_terminal() {
        let mock = MockHost::install().with_capabilities(&["storage", "project.read"]);
        config(&mock);
        let ctx = mock.invocation();
        let mut panel = AgentPanel::default();
        panel
            .handle(
                PICKER,
                ViewEvent::Message(json!({ "op": "select", "id": "a1" }).to_string()),
                &ctx,
            )
            .unwrap();
        let session = stored_sessions(&mock)[0].clone();

        panel
            .handle(
                WEB_TAB_ID,
                ViewEvent::from_tab_message(
                    session.key.clone(),
                    json!({ "op": "global-search" }).to_string(),
                ),
                &ctx,
            )
            .unwrap();

        assert!(mock.tab_messages().iter().any(|(tab, key, text)| {
            tab == WEB_TAB_ID
                && key == &session.key
                && text.contains("\"op\":\"toast\"")
                && text.contains("全局搜索")
        }));
    }

    #[test]
    fn pasting_an_image_saves_it_in_the_plugin_directory() {
        let mock = MockHost::install().with_capabilities(&["storage", "project.read"]);
        config(&mock);
        let ctx = mock.invocation();
        let mut panel = AgentPanel::default();
        panel
            .handle(
                PICKER,
                ViewEvent::Message(json!({ "op": "select", "id": "a1" }).to_string()),
                &ctx,
            )
            .unwrap();
        let session = stored_sessions(&mock)[0].clone();

        panel
            .handle(
                WEB_TAB_ID,
                ViewEvent::from_tab_message(
                    session.key.clone(),
                    json!({ "op": "paste-image", "mime": "image/png", "data": PNG_BASE64 })
                        .to_string(),
                ),
                &ctx,
            )
            .unwrap();

        let reply = mock
            .tab_messages()
            .iter()
            .filter(|(tab, key, text)| {
                tab == WEB_TAB_ID && key == &session.key && text.contains("image-path")
            })
            .last()
            .map(|(_, _, text)| serde_json::from_str::<Value>(text).unwrap())
            .expect("image-path 回执");
        let path = reply["path"].as_str().unwrap();
        // 落在插件私有目录，不需要任何 fs.* 授权。
        assert_eq!(
            path.rsplit_once('/').unwrap().0,
            "/openidea/plugin-data/mock/files"
        );
        assert!(path.ends_with(".png"), "{path}");
        let saved = host::fs::read_bytes(path).unwrap();
        assert_eq!(saved, decode_base64(PNG_BASE64).unwrap());
    }

    #[test]
    fn pasting_something_that_is_not_an_image_is_refused() {
        let mock = MockHost::install().with_capabilities(&["storage", "project.read"]);
        config(&mock);
        let ctx = mock.invocation();
        let mut panel = AgentPanel::default();
        panel
            .handle(
                PICKER,
                ViewEvent::Message(json!({ "op": "select", "id": "a1" }).to_string()),
                &ctx,
            )
            .unwrap();
        let session = stored_sessions(&mock)[0].clone();

        panel
            .handle(
                WEB_TAB_ID,
                ViewEvent::from_tab_message(
                    session.key.clone(),
                    json!({ "op": "paste-image", "mime": "text/plain", "data": "aGVsbG8=" })
                        .to_string(),
                ),
                &ctx,
            )
            .unwrap();

        assert!(mock.tab_messages().iter().any(|(tab, key, text)| {
            tab == WEB_TAB_ID && key == &session.key && text.contains("image-error")
        }));
    }

    #[test]
    fn notification_turn_survives_redraw_but_not_a_new_submission() {
        let mock = MockHost::install().with_capabilities(&["storage", "project.read"]);
        let ctx = mock.invocation();
        let mut panel = AgentPanel::default();
        let session = session_stub("1", "新会话", "agent-1", 1, 1, true);
        save_sessions(&ctx, &[session]).unwrap();
        let mut send = |value: Value| {
            panel
                .handle(
                    WEB_TAB_ID,
                    ViewEvent::from_tab_message("agent-1".to_owned(), value.to_string()),
                    &ctx,
                )
                .unwrap();
        };
        let prompt = json!({"op":"needs-action", "summary":"╭─ Ask ─", "line":17488,
                            "context":"选择", "turn":"a"});
        send(json!({"op":"session-input", "turn":"a"}));
        send(prompt.clone());
        assert!(!mock.notifications()[0].body.contains("第 17488 行"));
        send(json!({"op":"pty-input", "data":"\r"}));
        send(json!({"op":"history-append", "text":"1", "managed":true}));
        assert!(stored_sessions(&mock)[0].needs_action);
        send(json!({"op":"needs-action", "summary":"╭─ Ask ─", "line":18402,
                    "context":"输入", "turn":"a"}));
        assert_eq!(mock.notifications().len(), 1);
        send(json!({"op":"session-input", "turn":"b"}));
        send(prompt.clone());
        assert!(!stored_sessions(&mock)[0].needs_action);
        let mut next = prompt;
        next["turn"] = json!("b");
        send(next);
        assert_eq!(mock.notifications().len(), 2);
        for turn in ["c", "d"] {
            send(json!({"op":"session-input", "turn":turn}));
            send(json!({"op":"task-done", "summary":"Completed in", "turn":turn}));
            assert!(stored_sessions(&mock)[0].task_done);
        }
        assert_eq!(mock.notifications().len(), 4);
    }

    #[test]
    fn task_completion_sends_a_notification_once_per_unique_completion() {
        let mock = MockHost::install().with_capabilities(&["storage", "project.read"]);
        config(&mock);
        let ctx = mock.invocation();
        let mut panel = AgentPanel::default();
        panel
            .handle(
                PICKER,
                ViewEvent::Message(json!({ "op": "select", "id": "a1" }).to_string()),
                &ctx,
            )
            .unwrap();
        let session = stored_sessions(&mock)[0].clone();

        let completion = json!({
            "op": "task-done",
            "summary": "Completed in 13min18s",
            "context": "注意：流控覆盖走透明代理的会话\n└ Completed in 13min18s · ⚡ 161 tok/s"
        });
        panel
            .handle(
                WEB_TAB_ID,
                ViewEvent::from_tab_message(session.key.clone(), completion.to_string()),
                &ctx,
            )
            .unwrap();
        let notifications = mock.notifications();
        assert_eq!(notifications.len(), 1);
        assert_eq!(notifications[0].level, NotificationLevel::Info);
        assert_eq!(notifications[0].title, "Claude Code 任务完成");
        // 标题已经写明智能体，正文只保留会话标题和完成状态。
        assert!(!notifications[0].body.contains("Claude Code"));
        assert_eq!(notifications[0].body, "新会话：Completed in 13min18s");
        // 通知发出时同步把会话标成任务已完成。
        assert!(stored_sessions(&mock)[0].task_done);
        assert!(
            mock.view_messages()
                .iter()
                .any(|(view, text)| view == VIEW && text.contains(r#""taskDone":true"#))
        );

        // 用户提交新的输入后重新标成运行中。
        panel
            .handle(
                WEB_TAB_ID,
                ViewEvent::from_tab_message(
                    session.key.clone(),
                    json!({ "op": "history-append", "text": "再看一下" }).to_string(),
                ),
                &ctx,
            )
            .unwrap();
        assert!(!stored_sessions(&mock)[0].task_done);
        assert!(
            mock.view_messages()
                .iter()
                .rev()
                .any(|(view, text)| view == VIEW && text.contains(r#""taskDone":false"#))
        );

        // 拖动标签后透明代理重放旧输出：相同完成标识不再重复通知，但状态仍是已完成。
        panel
            .handle(
                WEB_TAB_ID,
                ViewEvent::from_tab_message(session.key.clone(), completion.to_string()),
                &ctx,
            )
            .unwrap();
        assert_eq!(mock.notifications().len(), 1);
        assert!(stored_sessions(&mock)[0].task_done);

        // 下一次任务完成：内容不同，照常通知。
        let next = json!({
            "op": "task-done",
            "summary": "Completed in 2s",
            "context": "已修复。\n└ Completed in 2s · ⚡ 90 tok/s"
        });
        panel
            .handle(
                WEB_TAB_ID,
                ViewEvent::from_tab_message(session.key.clone(), next.to_string()),
                &ctx,
            )
            .unwrap();
        let notifications = mock.notifications();
        assert_eq!(notifications.len(), 2);
        assert!(notifications[1].body.contains("Completed in 2s"));
    }

    #[test]
    fn an_approval_prompt_notifies_and_marks_the_session_needs_action() {
        let mock = MockHost::install().with_capabilities(&["storage", "project.read"]);
        config(&mock);
        let ctx = mock.invocation();
        let mut panel = AgentPanel::default();
        panel
            .handle(
                PICKER,
                ViewEvent::Message(json!({ "op": "select", "id": "a1" }).to_string()),
                &ctx,
            )
            .unwrap();
        let session = stored_sessions(&mock)[0].clone();
        let prompt = json!({
            "op": "needs-action",
            "summary": "Do you want to proceed?",
            "context": "test approval"
        });
        panel
            .handle(
                WEB_TAB_ID,
                ViewEvent::from_tab_message(session.key.clone(), prompt.to_string()),
                &ctx,
            )
            .unwrap();
        let notifications = mock.notifications();
        assert_eq!(notifications.len(), 1);
        assert_eq!(notifications[0].level, NotificationLevel::Warning);
        assert_eq!(notifications[0].title, "Claude Code 需要你操作");
        assert_eq!(notifications[0].body, "新会话：Do you want to proceed?");
        let saved = stored_sessions(&mock)[0].clone();
        assert!(saved.needs_action);
        assert!(!saved.task_done);
        assert!(
            mock.view_messages()
                .iter()
                .any(|(view, text)| view == VIEW && text.contains(r#""needsAction":true"#))
        );

        // 重放同一段授权提示：不重复通知，状态保持「需要操作」。
        panel
            .handle(
                WEB_TAB_ID,
                ViewEvent::from_tab_message(session.key.clone(), prompt.to_string()),
                &ctx,
            )
            .unwrap();
        assert_eq!(mock.notifications().len(), 1);
        assert!(stored_sessions(&mock)[0].needs_action);

        // 用户回应后提交新的输入：恢复「运行中」。
        panel
            .handle(
                WEB_TAB_ID,
                ViewEvent::from_tab_message(
                    session.key.clone(),
                    json!({ "op": "history-append", "text": "1" }).to_string(),
                ),
                &ctx,
            )
            .unwrap();
        let saved = stored_sessions(&mock)[0].clone();
        assert!(!saved.needs_action);
        assert!(!saved.task_done);
        assert!(
            mock.view_messages()
                .iter()
                .rev()
                .any(|(view, text)| view == VIEW && text.contains(r#""needsAction":false"#))
        );

        // 新的授权提示（不同前文）再次通知。
        panel
            .handle(
                WEB_TAB_ID,
                ViewEvent::from_tab_message(
                    session.key.clone(),
                    json!({
                        "op": "needs-action",
                        "summary": "Would you like to run the command?",
                        "context": "another command"
                    })
                    .to_string(),
                ),
                &ctx,
            )
            .unwrap();
        assert_eq!(mock.notifications().len(), 2);
        assert!(stored_sessions(&mock)[0].needs_action);
    }

    #[test]
    fn task_completion_without_a_summary_is_ignored() {
        let mock = MockHost::install().with_capabilities(&["storage", "project.read"]);
        config(&mock);
        let ctx = mock.invocation();
        let mut panel = AgentPanel::default();
        panel
            .handle(
                PICKER,
                ViewEvent::Message(json!({ "op": "select", "id": "a1" }).to_string()),
                &ctx,
            )
            .unwrap();
        let session = stored_sessions(&mock)[0].clone();
        panel
            .handle(
                WEB_TAB_ID,
                ViewEvent::from_tab_message(
                    session.key.clone(),
                    json!({ "op": "task-done", "summary": "   " }).to_string(),
                ),
                &ctx,
            )
            .unwrap();
        assert!(mock.notifications().is_empty());
    }

    #[test]
    fn completion_dedup_matches_the_full_status_line() {
        let first = completion_fingerprint("Completed in 2s · ⚡ 111 tok/s");
        let second = completion_fingerprint("Completed in 2s · ⚡ 90 tok/s");
        assert_ne!(first, second);
        assert_eq!(first, completion_fingerprint("Completed in 2s · ⚡ 111 tok/s"));
        let records = vec![CompletionRecord {
            fingerprint: first.clone(),
            summary: "Completed in 2s · ⚡ 111 tok/s".to_owned(),
            at_ms: 10_000,
        }];
        assert!(completion_dedup_hit(&records, &first, 11_000));
        assert!(!completion_dedup_hit(&records, &first, 15_000));
        assert!(!completion_dedup_hit(&records, &second, 11_000));
    }

    #[test]
    fn renaming_from_the_terminal_updates_window_and_panel_without_echoing_back() {
        let mock = MockHost::install().with_capabilities(&["storage", "project.read"]);
        config(&mock);
        let ctx = mock.invocation();
        let mut panel = AgentPanel::default();
        panel
            .handle(
                PICKER,
                ViewEvent::Message(json!({ "op": "select", "id": "a1" }).to_string()),
                &ctx,
            )
            .unwrap();
        let session = stored_sessions(&mock)[0].clone();

        // 用户在终端里敲 /rename 登录重构，终端页把新标题发给插件。
        panel
            .handle(
                WEB_TAB_ID,
                ViewEvent::from_tab_message(
                    session.key.clone(),
                    json!({ "op": "rename", "title": "登录重构" }).to_string(),
                ),
                &ctx,
            )
            .unwrap();

        // 面板里的会话标题更新。
        assert_eq!(stored_sessions(&mock)[0].title, "登录重构");
        // Web Tab 窗口标题更新。
        let tabs = mock.web_tabs();
        assert_eq!(
            tabs.get(&(WEB_TAB_ID.to_owned(), session.key.clone()))
                .unwrap()
                .title,
            "登录重构"
        );
        // 通知终端页更新标题。
        assert!(mock.tab_messages().iter().any(|(tab, key, text)| {
            tab == WEB_TAB_ID && key == &session.key && text.contains(r#""op":"title""#)
        }));
        // 不能再把 /rename 反向输入给终端，否则命令会被执行两遍。
        assert!(!mock.tab_messages().iter().any(|(tab, key, text)| {
            tab == WEB_TAB_ID && key == &session.key && text.contains("/rename 登录重构")
        }));
    }

    #[test]
    fn command_history_survives_reopening_the_terminal() {
        let mock = MockHost::install().with_capabilities(&["storage", "project.read"]);
        config(&mock);
        let ctx = mock.invocation();
        let mut panel = AgentPanel::default();
        panel
            .handle(
                PICKER,
                ViewEvent::Message(json!({ "op": "select", "id": "a1" }).to_string()),
                &ctx,
            )
            .unwrap();
        let session = stored_sessions(&mock)[0].clone();

        for text in ["git status", "   ", "npm test"] {
            panel
                .handle(
                    WEB_TAB_ID,
                    ViewEvent::from_tab_message(
                        session.key.clone(),
                        json!({ "op": "history-append", "text": text }).to_string(),
                    ),
                    &ctx,
                )
                .unwrap();
        }

        // 终端关闭后重新打开：页面用同一个 key 来拉历史，拿到之前发过的两条命令。
        panel
            .handle(
                WEB_TAB_ID,
                ViewEvent::from_tab_message(
                    session.key.clone(),
                    json!({ "op": "history-load" }).to_string(),
                ),
                &ctx,
            )
            .unwrap();
        let reply = mock
            .tab_messages()
            .iter()
            .filter(|(tab, key, text)| {
                tab == WEB_TAB_ID && key == &session.key && text.contains("history-data")
            })
            .last()
            .map(|(_, _, text)| serde_json::from_str::<Value>(text).unwrap())
            .expect("history-data 回执");
        assert_eq!(reply["entries"], json!(["git status", "npm test"]));
    }

    #[test]
    fn removing_a_session_clears_its_command_history() {
        let mock = MockHost::install().with_capabilities(&["storage", "project.read"]);
        config(&mock);
        let ctx = mock.invocation();
        let mut panel = AgentPanel::default();
        panel
            .handle(
                PICKER,
                ViewEvent::Message(json!({ "op": "select", "id": "a1" }).to_string()),
                &ctx,
            )
            .unwrap();
        let session = stored_sessions(&mock)[0].clone();
        panel
            .handle(
                WEB_TAB_ID,
                ViewEvent::from_tab_message(
                    session.key.clone(),
                    json!({ "op": "history-append", "text": "git status" }).to_string(),
                ),
                &ctx,
            )
            .unwrap();
        assert_eq!(load_history(&session.key), vec!["git status".to_owned()]);

        mock.answer_next_prompt(Some(&["ok"]));
        panel
            .handle(
                VIEW,
                ViewEvent::Message(json!({ "op": "remove", "id": session.id }).to_string()),
                &ctx,
            )
            .unwrap();
        assert!(load_history(&session.key).is_empty());
    }

    #[test]
    fn the_terminal_remembers_where_the_quick_panel_was_dragged() {
        let mock = MockHost::install().with_capabilities(&["storage", "project.read"]);
        config(&mock);
        host::storage::set(QUICK_KEY, QUICK_COMMANDS).unwrap();
        let ctx = mock.invocation();
        let mut panel = AgentPanel::default();
        panel
            .handle(
                PICKER,
                ViewEvent::Message(json!({ "op": "select", "id": "a1" }).to_string()),
                &ctx,
            )
            .unwrap();
        let session = stored_sessions(&mock)[0].clone();

        // 还没拖过：终端页面用默认的右下角。
        let tab = mock
            .web_tabs()
            .get(&(WEB_TAB_ID.to_owned(), session.key.clone()))
            .cloned()
            .unwrap();
        let params: TerminalTabParams =
            serde_json::from_str(tab.params.as_deref().unwrap()).unwrap();
        assert!(params.quick_position.is_none());

        // 拖动浮层后记住位置。
        panel
            .handle(
                WEB_TAB_ID,
                ViewEvent::from_tab_message(
                    session.key.clone(),
                    json!({ "op": "quick-position", "left": 120.5, "top": 90.25 }).to_string(),
                ),
                &ctx,
            )
            .unwrap();
        let saved = load_quick_position().expect("position");
        assert_eq!(saved.left, 120.5);
        assert_eq!(saved.top, 90.25);

        // 再开一个终端，位置跟着带过去。
        panel
            .handle(
                PICKER,
                ViewEvent::Message(json!({ "op": "select", "id": "a1" }).to_string()),
                &ctx,
            )
            .unwrap();
        let sessions = stored_sessions(&mock);
        let newest = sessions.last().unwrap().clone();
        let tab = mock
            .web_tabs()
            .get(&(WEB_TAB_ID.to_owned(), newest.key))
            .cloned()
            .unwrap();
        let params: TerminalTabParams =
            serde_json::from_str(tab.params.as_deref().unwrap()).unwrap();
        assert_eq!(params.quick_position.unwrap().left, 120.5);
    }

    #[test]
    fn the_recent_dialog_lists_sessions_by_last_used_and_switches() {
        let mock = MockHost::install().with_capabilities(&["storage", "project.read"]);
        let ctx = mock.invocation();
        let mut panel = AgentPanel::default();
        let older = session_stub("older", "旧会话", "agent-older", 100, 300, false);
        let newer = session_stub("newer", "新会话", "agent-newer", 200, 400, true);
        // 老记录没有 used_ms，按创建时间排。
        let legacy = session_stub("legacy", "老记录", "agent-legacy", 50, 0, false);
        save_sessions(&ctx, &[older.clone(), newer, legacy]).unwrap();

        panel
            .handle(
                RECENT,
                ViewEvent::Message(json!({ "op": "load" }).to_string()),
                &ctx,
            )
            .unwrap();
        let state = mock
            .view_messages()
            .iter()
            .rev()
            .find_map(|(view, text)| {
                (view == RECENT)
                    .then(|| serde_json::from_str::<Value>(text).ok())
                    .flatten()
            })
            .expect("recent state");
        let list = state["sessions"].as_array().unwrap();
        let ids: Vec<&str> = list
            .iter()
            .filter_map(|session| session["id"].as_str())
            .collect();
        assert_eq!(ids, vec!["newer", "older", "legacy"]);
        assert_eq!(list[0]["short"], short_id("newer"));
        assert_eq!(list[0]["running"], true);
        assert_eq!(list[0]["usedAt"], 400);
        assert_eq!(list[2]["usedAt"], 50);

        // 选中已停止的会话：按原 key 重新打开并带上恢复参数，同时刷新最近使用时间。
        panel
            .handle(
                RECENT,
                ViewEvent::Message(json!({ "op": "select", "id": "older" }).to_string()),
                &ctx,
            )
            .unwrap();
        let tab = mock
            .web_tabs()
            .get(&(WEB_TAB_ID.to_owned(), older.key.clone()))
            .cloned()
            .expect("reopened recent tab");
        assert_eq!(tab.title, "旧会话");
        let saved = stored_sessions(&mock);
        let focused = saved.iter().find(|session| session.id == "older").unwrap();
        assert!(focused.running);
        assert!(focused.used_ms > 400);
    }

    #[test]
    fn recent_dialog_opens_from_the_sidebar_button_and_command() {
        let mock = MockHost::install().with_capabilities(&["storage", "project.read"]);
        let ctx = mock.invocation();
        let mut panel = AgentPanel::default();
        let view = panel.render(VIEW, None, &ctx).unwrap();
        assert!(view.toolbar.iter().any(|button| button.id == "recent"));

        panel
            .handle(VIEW, ViewEvent::Button("recent".to_owned()), &ctx)
            .unwrap();
        assert_eq!(mock.revealed_views(), vec![RECENT.to_owned()]);
        assert!(
            mock.view_messages()
                .iter()
                .any(|(view, text)| view == RECENT && text.contains(r#""op":"state""#))
        );

        panel.run_command("recent", &ctx, None).unwrap();
        assert_eq!(mock.revealed_views(), vec![RECENT.to_owned(), RECENT.to_owned()]);
    }

    #[test]
    fn terminal_focus_and_shortcut_update_recent_sessions() {
        let mock = MockHost::install().with_capabilities(&["storage", "project.read"]);
        let ctx = mock.invocation();
        let mut panel = AgentPanel::default();
        let session = session_stub("s1", "会话", "agent-s1", 100, 100, true);
        save_sessions(&ctx, &[session.clone()]).unwrap();

        // 终端页重新可见/获得焦点时发 session-used，刷新最近使用时间。
        panel
            .handle(
                WEB_TAB_ID,
                ViewEvent::from_tab_message(
                    session.key.clone(),
                    json!({ "op": "session-used" }).to_string(),
                ),
                &ctx,
            )
            .unwrap();
        assert!(stored_sessions(&mock)[0].used_ms > 100);

        // 终端页按 ⌘E 发 recent-sessions，打开最近会话对话框。
        panel
            .handle(
                WEB_TAB_ID,
                ViewEvent::from_tab_message(
                    session.key.clone(),
                    json!({ "op": "recent-sessions" }).to_string(),
                ),
                &ctx,
            )
            .unwrap();
        assert!(mock.revealed_views().contains(&RECENT.to_owned()));

        // 从面板或最近会话里选中会话也会刷新最近使用时间。
        let mut saved = stored_sessions(&mock);
        saved[0].used_ms = 50;
        save_sessions(&ctx, &saved).unwrap();
        panel.focus_session(&session.id, &ctx).unwrap();
        assert!(stored_sessions(&mock)[0].used_ms > 50);
    }

    fn activate(id: &str) -> String {
        json!({ "op": "activate", "id": id }).to_string()
    }
    fn remove_json(id: &str) -> String {
        json!({ "op": "remove", "id": id }).to_string()
    }
}
