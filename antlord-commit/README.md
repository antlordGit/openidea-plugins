# antlord-commit

OpenIDEA 插件：读取提交面板中当前勾选的文件/代码块差异，通过 OpenAI Chat Completions 兼容接口生成提交信息，并安全回填到提交信息框。

## 功能

- 在 Commit 工具窗口的提交信息工具栏提供「antlord-commit: 生成提交信息」按钮。
- 只读取当前提交草稿中包含的改动，不会执行 git commit、push 或修改暂存区。
- 支持文件级和代码块级选择；差异超过 OpenIDEA 提供的 1 MiB 上限时按宿主截断后的内容继续生成。
- 通过 revision 做并发保护：生成期间用户改了提交内容或勾选项时，不覆盖用户输入。
- 支持 OpenAI Chat Completions 兼容接口。
- 在 **Settings › Plugins › antlord-commit** 中配置 Base URL、模型、API Key、系统提示词和温度。
- API Key 作为普通插件设置明文保存，插件会直接读取并在请求中使用。
- 传输层只允许 HTTPS，或者指向本机的 HTTP（`localhost`、`127.0.0.1`、`::1`）。首次访问未声明的模型地址时，OpenIDEA 会根据 `net:ask` 权限询问一次，选择「一直允许」后不再提示。

## 配置说明

插件设置页由 `settings.schema.json` 提供：

- `Base URL`：OpenAI 兼容接口地址，例如 `https://api.openai.com/v1`，也可以直接填写到 `/chat/completions`。
- `模型名称`：服务端实际提供的模型名。
- `系统提示词` 和 `温度`：用于控制生成结果。
- `大模型 API Key`：使用普通文本字段配置，直接显示明文；只填写 token，不需要手动添加 `Bearer ` 前缀。

升级前保存在插件 storage 中的旧 API Key 仍可兼容使用；普通设置中的新 API Key 优先使用。

## 本地构建

需要 Rust 1.97 或更新版本，并安装 `wasm32-wasip2`：

~~~sh
rustup target add wasm32-wasip2
rustup run nightly-2026-04-29 cargo test --manifest-path Cargo.toml
rustup run nightly-2026-04-29 cargo build --release --target wasm32-wasip2
mkdir -p dist
cp target/wasm32-wasip2/release/czw_git_commit.wasm dist/plugin.wasm
~~~

官方文档推荐使用：

~~~sh
openidea-plugin build
openidea-plugin link
~~~

链接后，在 **Settings › Plugins** 允许插件；修改代码后重新构建并执行 **Reload Plugins** 或「Reload from disk」。

## 权限说明

插件声明以下权限：

- `vcs.read`：读取当前提交草稿及勾选的 diff。
- `vcs.write`：将模型生成的文本回填到提交信息框。
- `net:ask`：访问用户在设置中配置的模型服务（HTTPS，或本机 HTTP）。
- `storage`：兼容读取升级前保存的 API Key。

插件不会自动提交或推送，生成的文本仍需用户检查后点击 Commit。
