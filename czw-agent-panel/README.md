# antlord-agents（antlord-agent-panel）

右侧边栏的 AI antlord-agents面板：为 Claude Code、Codex、CodeBuddy 等 CLI 智能体配置名称、命令和参数。
每次新建会话都会在**主体编辑器区域创建一个独立窗口（Web Tab）**，这个窗口内部只实例化一个 PTY；因此一个会话对应一个窗口，一个窗口对应一个终端实例。

## 安装（开发中）

```sh
openidea-plugin build czw-agent-panel
openidea-plugin check czw-agent-panel
cargo test --manifest-path czw-agent-panel/Cargo.toml --lib
openidea-plugin link czw-agent-panel     # 然后在设置 › 插件里授权
```

权限：

- `storage`、`project.read`（必选，低风险）：保存配置与会话、读取项目根目录。
- `process:<命令>`（可选，高风险）：允许 Web Tab 的 PTY 直接启动对应智能体或 shell；未授权时页面会依次尝试已授权的 shell。

## 用法

1. 打开右侧边栏的「antlord-agents」，或点状态栏的「智能体」。
2. 工具栏可配置智能体、刷新、全选和新建会话。参数按 shell 规则拆分，支持引号和反斜杠；可为每个智能体填写插件包内的相对 SVG 图标路径，或点击「上传 PNG」从本机选择 PNG 图标。
3. 点 **＋** 选择已配置的智能体：
   - 在当前项目根目录打开一个主体区域 Web Tab，标题只显示会话纯标题，标签图标显示智能体 SVG；
   - Web Tab 页面加载 xterm.js，并只创建一个属于自己的 PTY；
   - 会话列表新增「运行中」记录，并在会话标题左侧显示相同的智能体图标。
4. 点会话会重新聚焦同一个 Web Tab，不会创建第二个 PTY。已停止的会话会按原有恢复逻辑尝试继续对话，找不到会话 id 时先询问是否新开。
5. 在侧边栏双击会话标题可以改名；运行中的 Web Tab 会收到 `/rename 新标题` 输入。
6. 关闭会话前只确认一次；确认后直接关闭对应 Web Tab。页面卸载会销毁它的 PTY，多个会话可以同时关闭，不需要等待前一个终端退出。

## 快捷指令

「配置」弹框分成两个标签页：**配置智能体** 和 **配置快捷指令**，一次「保存」同时生效。

每条快捷指令有名称、指令内容和「启用」开关；未启用的指令仍然保留在配置里，只是不出现在终端页面。

终端页面没有顶部标题/状态栏，终端占满整个 Web Tab；快捷指令是一组**浮在右下角的胶囊**：

- 点一下胶囊：先向终端发送 `Ctrl-A` `Ctrl-K`（到行首 + 删到行尾），清掉输入框里已经有的文字，再输入指令内容并回车，所以是「覆盖并立即执行」；
- 一行最多展示 3 条，超出的部分横向滚动查看（普通鼠标滚轮在浮层上也会映射成横向滚动）；
- 拖动胶囊可以调整顺序，松手后按新顺序保存，所有开着的终端页面一起更新；
- 拖动左侧的六点手柄可以移动整条浮层，松手后位置存进插件存储（超出边界会自动夹回可见区域），下次打开终端还停在原处；
- 浮层只在有启用中的指令时出现，切换回终端标签页会重新拉一次配置，改完不用重开会话；
- 悬停胶囊会显示自绘的玻璃提示气泡（命令名 + 完整内容，限宽 420px、限高 38vh 并底部渐隐），不使用系统原生 `title` —— 原生 tooltip 是浅色大框，指令一长就会糊满屏幕。

这两个控制键在 readline 和 Claude Code 里都是默认绑定（行首 / 删到行尾），因此主终端和退回 shell 两种情况都成立。

## 图标

在「配置智能体」弹框中可以直接点击「上传 PNG」，通过系统文件选择器选择 PNG 图标。插件会把图标保存为 `data:image/png;base64,...`，并同时显示在会话列表和 Web Tab 标题栏；PNG 解码后不能超过 32 KiB，尺寸还需符合 OpenIDEA Web Tab 的 1×1 至 256×256 限制。

原有的插件包内 SVG 路径仍然兼容，例如 `icons/claude.svg` 或本插件自带的 `icons/agents.svg`。路径必须是相对路径、以 `.svg` 结尾，不能是绝对路径、URL、路径穿越路径或 inline SVG 内容。未填写图标时，Web Tab 使用内置 `terminal` 图标，会话列表不显示智能体图标。

## 会话 id 与标题

会话 id 是智能体自己分配的。插件按命令名识别 claude、codebuddy、codex 和 mcode，并在需要恢复时从各自存储中查找 id；不认识的命令按原命令重启。

claude / codebuddy 的 `/rename` 标题会从各自的 `custom-title.json` 同步回面板；codex / mcode 只支持面板向终端发送改名输入。

## 按项目隔离

会话存储键由项目根目录计算，切换项目就切换到另一组会话；切回原项目记录仍在。

## 实现要点

| 文件 | 作用 |
| --- | --- |
| `plugin.toml` | API 1.23、Web Tab、面板、配置对话框、命令和权限声明 |
| `src/lib.rs` | 会话存储、Web Tab 生命周期、恢复、标题同步、快捷指令和面板消息处理 |
| `web/terminal.html` | 主体区域终端页面：xterm.js、PTY 消息桥接、shell 退路、可拖动的快捷指令浮层 |
| `web/xterm.js` / `web/addon-fit.js` / `web/xterm.css` | 随插件打包的 xterm.js 资源；CSP 无网络，因此不使用 CDN |
| `web/panel.html` | 侧边栏会话面板 |
| `web/settings.html` | 配置对话框：配置智能体 / 配置快捷指令两个标签页 |

核心链路：

- `host::open_web_tab` 用 `agent-<id>` 作为 key，在主体区域创建或聚焦一个窗口；
- `terminal.html` 通过官方 Web frame PTY 协议发送 `pty-spawn`、`pty-input`、`pty-resize`、`pty-kill`，并确认 `pty-data`；
- Web Tab 标题只显示会话纯标题；PTY 退出、页面卸载或 Web Tab 关闭时，插件都会把对应会话立即标记为「已停止」；
- 批量关闭直接调用 `host::close_web_tab`，所有目标窗口立即进入关闭流程。

## 已知限制

- Web frame PTY 的工作目录固定为当前项目根目录，不能像 `open_terminal_session_in` 一样指定子目录。
- 每个插件最多同时拥有 8 个 Web frame PTY。
- `process:<命令>` 必须在插件权限中声明并由用户授予；自定义命令未获授权时，需要至少授予一个 shell（如 `process:zsh` 或 `process:bash`）作为退路。
- 这是插件自绘的 xterm.js 终端，不是 IDE 原生 Terminal 工具窗口标签；但每个窗口与 PTY 的生命周期是一一对应的。
- 插件页面受沙箱 CSP 约束，xterm.js 资源必须随插件打包，不能从 CDN 加载。
- 会话标题默认是「新会话」；改名是否被智能体接受取决于它是否支持 `/rename`。
