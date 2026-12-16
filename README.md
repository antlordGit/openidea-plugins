# openidea-plugins

OpenIDEA 插件集合，由发布者 `antlord` 维护。

## 插件

- `antlord.agent-panel`：智能体终端面板插件，源码目录为 `czw-agent-panel`。
  - 在右侧边栏管理 Claude Code、Codex、CodeBuddy 等 CLI 智能体会话；
  - 每个会话在主体区域打开独立的 Web Tab 终端；
  - 支持快捷指令浮层、粘贴图片、全局搜索快捷键等。
- `antlord.commit`：智能体提交信息插件，源码目录为 `czw-git-commit`。
  - 读取提交面板中当前勾选的文件/代码块差异；
  - 通过 OpenAI Chat Completions 兼容接口生成提交信息并回填到提交信息框。

## 目录结构

```text
czw-agent-panel/   antlord.agent-panel 插件源码
czw-git-commit/    antlord.commit 插件源码
```

每个插件目录下的 `README.md` 提供该插件的安装、权限、用法和实现说明。

## 官方文档

- [OpenIDEA 插件快速入门](https://openidea.sh/zh/plugins/quickstart) —— 插件开发、构建、检查与发布指南。
- [打包与签名](https://openidea.sh/zh/plugins/publishing/packaging) —— 发布者密钥、签名插件包和本地检查。
- [审核规则与安全](https://openidea.sh/zh/plugins/publishing/policy) —— 公共市场的审核、权限和签名规则。
- [社区插件登记仓库](https://github.com/l0ng-ai/openidea-plugins) —— 公共市场的发布者与版本登记入口。

## 开发

插件使用 `openidea-plugin` CLI 构建、检查和本地链接：

```sh
openidea-plugin build czw-agent-panel
openidea-plugin check czw-agent-panel
openidea-plugin link czw-agent-panel
```

`czw-git-commit` 同理，将目录名替换为 `czw-git-commit`。

## 联系作者

- 微信：`lxziczw`（添加时请备注来意，欢迎反馈问题和建议）
