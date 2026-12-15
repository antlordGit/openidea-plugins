# openidea-plugins

OpenIDEA 插件集合。

当前包含：

- `antlord.agent-panel`：智能体终端面板插件，源码目录为 `czw-agent-panel`。
- `antlord.commit`：智能体提交信息插件，源码目录为 `czw-git-commit`。

## 官方文档

- [OpenIDEA 插件快速入门](https://openidea.sh/zh/plugins/quickstart) —— 插件开发、构建、检查与发布指南。
- [打包与签名](https://openidea.sh/zh/plugins/publishing/packaging) —— 发布者密钥、签名插件包和本地检查。
- [审核规则与安全](https://openidea.sh/zh/plugins/publishing/policy) —— 公共市场的审核、权限和签名规则。
- [社区插件登记仓库](https://github.com/l0ng-ai/openidea-plugins) —— 公共市场的发布者与版本登记入口。

## 发布插件

公共市场发布由三部分组成：公开源码仓库、GitHub Release 中的签名 `.oiplugin` 包，以及社区登记仓库中的插件版本条目。当前公共源码仓库为 [antlordGit/openidea-plugins](https://github.com/antlordGit/openidea-plugins)，发布者 ID 为 `antlord`。

### 1. 修改版本并推送源码

每次发布使用新的语义化版本号，例如 `0.1.1`。修改要发布的插件的 `plugin.toml` 版本号；如果两个插件都更新，则两个清单都使用同一个新版本号。

```sh
cd /Users/chenzhiwei/work/gitcode/openidea-plugin
# 修改对应 plugin.toml 的 version 后，再提交并推送
git add czw-agent-panel/plugin.toml czw-git-commit/plugin.toml README.md
git commit -m 'release: antlord plugins v0.1.1'
git push github 2026-12-15
```

只发布一个插件时，只提交对应插件目录；不要把 `.DS_Store`、`.cargo-target/`、`.openidea/` 或本地 `release/` 包目录加入 Git。

### 2. 构建并检查

```sh
openidea-plugin build czw-agent-panel
openidea-plugin build czw-git-commit
openidea-plugin check czw-agent-panel
openidea-plugin check czw-git-commit
```

只更新一个插件时，可以只执行对应目录的构建和检查。构建会生成或更新插件目录下的 `dist/plugin.wasm`。

### 3. 使用原发布者密钥签名打包

发布者密钥只生成一次，后续版本必须继续使用同一把密钥。当前私钥位置为 `.openidea/antlord-publisher.key`。该文件必须保持私密，不要提交到 Git、上传到 Release 或粘贴到聊天中。

```sh
VERSION=0.1.1
KEY=.openidea/antlord-publisher.key
mkdir -p release
openidea-plugin pack czw-agent-panel --key "$KEY" --publisher antlord --out "release/antlord.agent-panel-$VERSION.oiplugin"
openidea-plugin pack czw-git-commit --key "$KEY" --publisher antlord --out "release/antlord.commit-$VERSION.oiplugin"
openidea-plugin check "release/antlord.agent-panel-$VERSION.oiplugin"
openidea-plugin check "release/antlord.commit-$VERSION.oiplugin"
shasum -a 256 "release/antlord.agent-panel-$VERSION.oiplugin" "release/antlord.commit-$VERSION.oiplugin"
```

只发布一个插件时，省略另一个插件的打包和检查命令。记录每个包的 SHA-256，后面登记市场版本时必须使用完全相同的值。

### 4. 创建 GitHub Release

一个版本可以包含两个插件包。使用新的 tag，不能覆盖旧 Release：

```sh
gh release create v0.1.1 release/antlord.agent-panel-0.1.1.oiplugin release/antlord.commit-0.1.1.oiplugin --repo antlordGit/openidea-plugins --target 2026-12-15 --title "OpenIDEA plugins v0.1.1" --notes "更新 antlord.agent-panel 与 antlord.commit。"
```

只发布一个插件时，只上传对应的 `.oiplugin` 文件。创建后确认 Release 不是 Draft，并保存资产下载地址，例如：

```text
https://github.com/antlordGit/openidea-plugins/releases/download/v0.1.1/antlord.agent-panel-0.1.1.oiplugin
```

### 5. 更新官方市场登记条目

官方市场使用社区登记仓库的 PR 流程，不需要在源码仓库中运行 `openidea-plugin index`。在登记仓库 fork 中创建分支，并在对应插件文件追加新的 `[[versions]]`，保留旧版本：

```toml
# plugins/antlord.agent-panel.toml
repository = "https://github.com/antlordGit/openidea-plugins"

[[versions]]
version = "0.1.1"
package = "https://github.com/antlordGit/openidea-plugins/releases/download/v0.1.1/antlord.agent-panel-0.1.1.oiplugin"
sha256 = "新版本 SHA-256"
```

另一个插件对应 `plugins/antlord.commit.toml`。已经登记过的 `publishers/antlord.toml` 不需要重复修改；只有更换发布者密钥时才需要按官方密钥轮换流程更新它。

登记仓库本地校验并提交 PR：

```sh
python3 scripts/registry.py validate
git switch -c publish/antlord-v0.1.1
git add plugins/antlord.agent-panel.toml plugins/antlord.commit.toml
git commit -m 'release: register antlord plugins v0.1.1'
git push -u origin publish/antlord-v0.1.1
# 在 GitHub 上向 l0ng-ai/openidea-plugins/main 创建 Pull Request
```

PR 的版本条目必须满足：Release 下载地址可访问、SHA-256 与包文件一致、包通过 `openidea-plugin check`，并且使用 `antlord` 发布者密钥签名。官方 CI 和维护者合并 PR 后，市场索引通常会在一小时内同步。

### 6. 密钥轮换

不要为了发布新版本重新执行 `keygen`。如果私钥丢失或必须更换密钥，需要先使用旧密钥为新公钥生成背书，并按照官方文档更新发布者登记；否则已安装插件更新时会被视为签名者发生变化。