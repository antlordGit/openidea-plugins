use openidea_plugin::{
    CommitDraft, Error, HttpRequest, Invocation, NotificationLevel, Plugin, host, register_plugin,
    views::{Body, View, ViewEvent, Viewport, Views},
};
use serde_json::{Value, json};
use url::{Host, Url};

const DEFAULT_PROMPT: &str = "你是资深软件工程师。请根据提供的 Git diff 用简体中文生成准确、简洁的业务提交信息，说明改动目的和主要内容。使用 Conventional Commits 格式，仅输出提交信息，不要 Markdown 代码围栏，不要编造未出现的功能。";

/// The view that edits the API key, and the plugin-storage entry behind it.
const KEY_VIEW: &str = "key";
const KEY_STORAGE: &str = "api-key";

#[derive(Default)]
pub struct GitCommit;

impl Plugin for GitCommit {
    fn run_command(
        &mut self,
        id: &str,
        _ctx: &Invocation,
        _arg: Option<&str>,
    ) -> Result<Option<String>, Error> {
        match id {
            "generate" => {
                generate()?;
                Ok(None)
            }
            other => Err(format!("未知命令：{other}").into()),
        }
    }
}

impl Views for GitCommit {
    fn render(
        &mut self,
        view: &str,
        _viewport: Option<Viewport>,
        _ctx: &Invocation,
    ) -> Result<View, Error> {
        let body = match view {
            KEY_VIEW => key_page(api_key().as_deref()),
            _ => return Err(format!("未知视图：{view}").into()),
        };
        Ok(View::new(Body::Html(body)))
    }

    fn handle(&mut self, view: &str, event: ViewEvent, _ctx: &Invocation) -> Result<(), Error> {
        let ViewEvent::Message(text) = event else {
            return Ok(());
        };
        match view {
            KEY_VIEW => handle_key_message(&text),
            _ => Err(format!("未知视图：{view}").into()),
        }
    }
}

fn handle_key_message(text: &str) -> Result<(), Error> {
    let message: Value =
        serde_json::from_str(text).map_err(|_| Error::from("API Key 面板的消息不是有效 JSON。"))?;
    match message["op"].as_str().unwrap_or_default() {
        "save" => {
            let key = message["value"]
                .as_str()
                .unwrap_or_default()
                .trim()
                .to_owned();
            if key.is_empty() {
                return Err("API Key 不能为空。".into());
            }
            host::storage::set(KEY_STORAGE, &key)?;
            report(&key, "已保存")
        }
        "clear" => {
            host::storage::delete(KEY_STORAGE)?;
            report("", "已清除")
        }
        _ => Ok(()),
    }
}

/// Tells the page what is stored now; the input keeps what the user typed.
fn report(key: &str, status: &str) -> Result<(), Error> {
    let preview = if key.trim().is_empty() {
        "未设置".to_owned()
    } else {
        mask(key)
    };
    host::post_view_message(
        KEY_VIEW,
        &json!({ "op": "state", "status": status, "preview": preview }).to_string(),
    )
}

/// The stored API key, sent verbatim as the authorization header.
fn api_key() -> Option<String> {
    host::storage::get(KEY_STORAGE)
        .ok()
        .flatten()
        .map(|key| key.trim().to_owned())
        .filter(|key| !key.is_empty())
}

fn generate() -> Result<(), Error> {
    let base =
        host::setting_string("baseUrl").unwrap_or_else(|| "https://api.openai.com/v1".into());
    let endpoint = endpoint(&base).map_err(Error::from)?;
    let model = host::setting_string("model").unwrap_or_else(|| "gpt-4o-mini".into());
    if model.trim().is_empty() {
        return Err("请在插件设置中填写模型名称。".into());
    }
    let prompt = host::setting_string("systemPrompt").unwrap_or_else(|| DEFAULT_PROMPT.into());
    let temperature = host::setting_number("temperature").unwrap_or(0.3);
    if !temperature.is_finite() || !(0.0..=2.0).contains(&temperature) {
        return Err("温度必须在 0 到 2 之间。".into());
    }
    let configured_key = host::setting_string("apiKey")
        .map(|key| key.trim().to_owned())
        .filter(|key| !key.is_empty());
    let legacy_key = if configured_key.is_none() {
        api_key()
    } else {
        None
    };
    let authorization = match (configured_key.as_deref(), legacy_key.as_deref()) {
        (Some(key), _) => format!("Bearer {key}"),
        (None, Some(key)) => key.to_owned(),
        (None, None) => return Err("请先在插件设置中配置大模型 API Key。".into()),
    };

    let draft = host::pending_commit()?.ok_or("当前项目没有 Git 仓库，或提交面板不可用。")?;
    let changes = describe_changes(&draft).map_err(Error::from)?;
    if !draft.message.trim().is_empty()
        && !host::confirm("生成提交信息", "生成结果将替换当前提交信息。继续吗？")?
    {
        return Ok(());
    }
    let body = request_body(&model, &prompt, temperature, &changes);
    let mut req =
        HttpRequest::post(&endpoint, body.into_bytes()).header("Content-Type", "application/json");
    req = req.header("Authorization", &authorization);
    req.timeout_ms = Some(50_000);
    let _task = host::begin_task("正在生成提交信息", false);
    let response = host::fetch(&req)?;
    if !(200..300).contains(&response.status) {
        return Err(format!(
            "模型接口请求失败（HTTP {}），请检查模型配置和服务端状态。",
            response.status
        )
        .into());
    }
    let message = parse_response(&response.body).map_err(Error::from)?;
    match host::set_commit_message(draft.revision, &message) {
        Err(Error::Stale) => {
            Err("生成期间提交内容或勾选项已更改，原提交信息已保留，请重新生成。".into())
        }
        Err(e) => Err(e),
        Ok(()) => {
            host::notify(
                NotificationLevel::Info,
                "antlord-commit",
                "提交信息已生成，请检查后提交。",
            );
            Ok(())
        }
    }
}

fn endpoint(base: &str) -> Result<String, String> {
    let mut url =
        Url::parse(base.trim()).map_err(|_| "Base URL 无效，请填写完整的接口地址。".to_string())?;
    let transport_ok = match url.scheme() {
        "https" => true,
        // Plain HTTP is only for a server on this machine, as the host allows.
        "http" => is_loopback(&url),
        _ => false,
    };
    if !transport_ok
        || url.host_str().is_none()
        || !url.username().is_empty()
        || url.password().is_some()
        || url.query().is_some()
        || url.fragment().is_some()
    {
        return Err(
            "Base URL 必须是 HTTPS 地址，或指向本机的 HTTP 地址（localhost、127.0.0.1、::1），且不含用户名、密码、查询或片段。"
                .into(),
        );
    }
    let path = url.path().trim_end_matches('/');
    let path = if path.ends_with("/chat/completions") {
        path.to_owned()
    } else {
        format!("{path}/chat/completions")
    };
    url.set_path(&path);
    Ok(url.into())
}

/// Whether the URL points at this machine, where plain HTTP is accepted.
fn is_loopback(url: &Url) -> bool {
    match url.host() {
        Some(Host::Domain(host)) => host.eq_ignore_ascii_case("localhost"),
        Some(Host::Ipv4(ip)) => ip.is_loopback(),
        Some(Host::Ipv6(ip)) => ip.is_loopback(),
        None => false,
    }
}

fn describe_changes(draft: &CommitDraft) -> Result<String, String> {
    if draft.changes.is_empty() {
        return Err("没有勾选任何改动，请先在提交面板勾选文件或代码块。".into());
    }
    if draft.changes.iter().any(|c| c.truncated) {
        return Err("勾选的代码差异超过 IDE 的 1 MiB 限制，请减少本次选择后重试。".into());
    }
    let mut out = String::new();
    for c in &draft.changes {
        let path = c
            .path
            .strip_prefix(&c.repository)
            .unwrap_or(&c.path)
            .trim_start_matches('/');
        out.push_str(&format!("\n文件：{}（{}）\n", path, c.status));
        if let Some(old) = &c.old_path {
            out.push_str(&format!(
                "原路径：{}\n",
                old.strip_prefix(&c.repository)
                    .unwrap_or(old)
                    .trim_start_matches('/')
            ));
        }
        match &c.diff {
            Some(diff) => {
                out.push_str(diff);
                out.push('\n');
            }
            None => out.push_str("[二进制文件或无文本差异]\n"),
        }
    }
    Ok(out)
}

fn request_body(model: &str, prompt: &str, temperature: f64, changes: &str) -> String {
    json!({"model":model.trim(),"temperature":temperature,"stream":false,"messages":[{"role":"system","content":prompt},{"role":"user","content":format!("请根据以下已勾选的代码改动生成提交信息：\n{changes}")}]}).to_string()
}

fn parse_response(body: &[u8]) -> Result<String, String> {
    let value: Value =
        serde_json::from_slice(body).map_err(|_| "模型返回的响应不是有效 JSON。".to_string())?;
    let text = value
        .pointer("/choices/0/message/content")
        .and_then(Value::as_str)
        .ok_or("模型响应缺少文本内容，请检查接口是否兼容 Chat Completions。")?
        .trim();
    if text.is_empty() {
        return Err("模型返回的提交信息为空。".into());
    }
    Ok(text.to_owned())
}

/// A key as the panel shows it when masked: scheme prefix kept, token cut short.
fn mask(key: &str) -> String {
    let key = key.trim();
    let (scheme, token) = match key.split_once(' ') {
        Some((scheme, rest)) => (format!("{scheme} "), rest.trim()),
        None => (String::new(), key),
    };
    let chars: Vec<char> = token.chars().collect();
    if chars.len() <= 4 {
        return format!("{scheme}••••");
    }
    let tail: String = chars[chars.len() - 2..].iter().collect();
    format!("{scheme}••••{tail}")
}

fn html_escape(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for c in text.chars() {
        match c {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&#39;"),
            _ => out.push(c),
        }
    }
    out
}

const KEY_PAGE: &str = r##"<!doctype html>
<html>
<head>
<meta charset="utf-8">
<style>
  :root { color-scheme: light dark; }
  body { margin: 0; padding: 12px; background: Canvas; color: CanvasText;
         font: 13px/1.5 system-ui, -apple-system, "Segoe UI", sans-serif; }
  h1 { margin: 0 0 6px; font-size: 13px; font-weight: 600; }
  .hint { margin: 0 0 12px; font-size: 12px; opacity: .75; }
  code { font-family: ui-monospace, SFMono-Regular, Menlo, monospace; }
  .row { display: flex; gap: 6px; align-items: center; }
  input { flex: 1; min-width: 0; padding: 5px 8px; font: inherit; color: FieldText;
          background: Field; border: 1px solid GrayText; border-radius: 5px; }
  button { padding: 5px 10px; font: inherit; color: ButtonText; background: ButtonFace;
           border: 1px solid GrayText; border-radius: 5px; cursor: pointer; }
  button.eye { padding: 5px 8px; }
  .status { margin-top: 10px; font-size: 12px; opacity: .8; min-height: 16px;
            word-break: break-all; }
</style>
</head>
<body>
<h1>大模型 API Key</h1>
<p class="hint">原样作为 <code>Authorization</code> 请求头发送；需要 Bearer 前缀时请连同前缀一起填，例如
<code>Bearer magpie</code>。</p>
<div class="row">
  <input id="v" type="password" value="__VALUE__" placeholder="Bearer magpie"
         spellcheck="false" autocomplete="off" aria-label="大模型 API Key">
  <button class="eye" id="eye" type="button" title="显示明文" aria-label="显示明文">显示</button>
  <button id="save" type="button">保存</button>
  <button id="clear" type="button">清除</button>
</div>
<div class="status" id="s">__STATUS__</div>
<script>
  var field = document.getElementById('v');
  var eye = document.getElementById('eye');
  var status = document.getElementById('s');
  function look(masked) {
    eye.textContent = masked ? '显示' : '隐藏';
    eye.title = masked ? '显示明文' : '隐藏明文';
    eye.setAttribute('aria-label', eye.title);
  }
  eye.onclick = function () {
    var masked = field.type === 'password';
    field.type = masked ? 'text' : 'password';
    look(!masked);
  };
  document.getElementById('save').onclick = function () {
    openidea.postMessage(JSON.stringify({ op: 'save', value: field.value }));
  };
  document.getElementById('clear').onclick = function () {
    field.value = '';
    field.type = 'password';
    look(true);
    openidea.postMessage(JSON.stringify({ op: 'clear' }));
  };
  openidea.onMessage(function (text) {
    try {
      var m = JSON.parse(text);
      if (m.op === 'state') status.textContent = m.status + '：' + m.preview;
    } catch (e) {}
  });
</script>
</body>
</html>
"##;

fn key_page(key: Option<&str>) -> String {
    let value = html_escape(key.unwrap_or_default());
    let status = match key.filter(|key| !key.trim().is_empty()) {
        Some(key) => format!("已保存：{}", mask(key)),
        None => "未设置：填写后点保存".to_owned(),
    };
    KEY_PAGE
        .replace("__VALUE__", &value)
        .replace("__STATUS__", &html_escape(&status))
}

register_plugin!(GitCommit, views);

#[cfg(test)]
mod tests {
    use super::*;
    use openidea_plugin::CommitChange;

    #[test]
    fn url_validation_and_paths() {
        assert_eq!(
            endpoint("https://example.com/v1/").unwrap(),
            "https://example.com/v1/chat/completions"
        );
        assert_eq!(
            endpoint("https://example.com/v1/chat/completions").unwrap(),
            "https://example.com/v1/chat/completions"
        );
        assert!(endpoint("http://example.com/v1").is_err());
        assert!(endpoint("https://user:pass@example.com/v1").is_err());
        assert!(endpoint("https://example.com/v1?key=x").is_err());
    }
    #[test]
    fn local_endpoints_accept_plain_http_only_on_this_machine() {
        assert_eq!(
            endpoint("http://127.0.0.1:3425/v1/chat/completions").unwrap(),
            "http://127.0.0.1:3425/v1/chat/completions"
        );
        assert_eq!(
            endpoint("http://localhost:3425/v1/").unwrap(),
            "http://localhost:3425/v1/chat/completions"
        );
        assert_eq!(
            endpoint("http://[::1]:3425/v1").unwrap(),
            "http://[::1]:3425/v1/chat/completions"
        );
        assert!(endpoint("http://example.com/v1").is_err());
        assert!(endpoint("http://api.openai.com/v1/chat/completions").is_err());
        assert!(endpoint("ftp://127.0.0.1/v1").is_err());
    }
    #[test]
    fn the_panel_masks_the_key_and_keeps_it_out_of_html() {
        assert_eq!(mask("Bearer magpie"), "Bearer ••••ie");
        assert_eq!(mask("magpie"), "••••ie");
        assert_eq!(mask("abc"), "••••");
        assert_eq!(mask("  Bearer   magpie  "), "Bearer ••••ie");
        let page = key_page(Some("Bearer magpie"));
        assert!(page.contains(r#"value="Bearer magpie""#));
        assert!(page.contains("已保存：Bearer ••••ie"));
        assert!(page.contains(r#"type="password""#));
        assert!(key_page(Some("Bearer \"q\"")).contains("value=\"Bearer &quot;q&quot;\""));
        assert!(key_page(None).contains("未设置"));
    }
    #[test]
    fn changes_only_include_draft_and_refuse_truncation() {
        let mut draft = CommitDraft {
            changes: vec![CommitChange {
                repository: "/p".into(),
                path: "/p/src/a.rs".into(),
                status: "modified".into(),
                diff: Some("+new business behavior".into()),
                ..Default::default()
            }],
            ..Default::default()
        };
        let text = describe_changes(&draft).unwrap();
        assert!(text.contains("src/a.rs"));
        assert!(text.contains("+new business behavior"));
        draft.changes[0].truncated = true;
        assert!(describe_changes(&draft).is_err());
        draft.changes.clear();
        assert!(describe_changes(&draft).is_err());
    }
    #[test]
    fn request_and_response_use_chat_completions() {
        let body: Value =
            serde_json::from_str(&request_body(" model ", "system", 0.3, "+diff")).unwrap();
        assert_eq!(body["model"], "model");
        assert_eq!(
            body["messages"][1]["content"],
            "请根据以下已勾选的代码改动生成提交信息：\n+diff"
        );
        assert_eq!(
            parse_response(br#"{"choices":[{"message":{"content":" feat: test \n"}}]}"#).unwrap(),
            "feat: test"
        );
        assert!(parse_response(br#"{"choices":[]}"#).is_err());
    }
}
