//! The unauthenticated `/setup` page and the admin-only settings endpoint.

use axum::extract::{Extension, Request, State};
use axum::http::{HeaderMap, HeaderValue, Uri, header};
use axum::response::{Html, IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};

use crate::config;
use crate::rest::{ApiError, ApiJson, AppState, RequestId, require_admin, setup_principal};

fn html_escape(text: &str) -> String {
    text.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
        .replace('\'', "&#39;")
}

fn request_origin(headers: &HeaderMap) -> String {
    let scheme = headers
        .get("x-forwarded-proto")
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.split(',').next())
        .map(str::trim)
        .filter(|value| matches!(*value, "http" | "https"))
        .unwrap_or("http");
    let host = headers
        .get("x-forwarded-host")
        .or_else(|| headers.get(header::HOST))
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.split(',').next())
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .unwrap_or("localhost");
    format!("{scheme}://{host}")
}

fn client_json(endpoint: &str, token: &str, deferred: bool) -> String {
    let mut entry = serde_json::Map::new();
    entry.insert("url".to_owned(), serde_json::json!(endpoint));
    entry.insert(
        "headers".to_owned(),
        serde_json::json!({ "Authorization": format!("Bearer {token}") }),
    );
    if deferred {
        entry.insert("deferred".to_owned(), serde_json::json!(true));
    }
    serde_json::to_string_pretty(&serde_json::json!({
        "mcpServers": { "ego-bridge": entry }
    }))
    .unwrap_or_default()
}

fn setup_json(
    endpoint: &str,
    token: Option<&str>,
    query_token: bool,
) -> (String, String, Option<String>) {
    let token = token.unwrap_or("<TOKEN>");
    let kimi_json = client_json(endpoint, token, true);
    let generic_json = client_json(endpoint, token, false);
    let query_json = query_token.then(|| {
        let encoded = url::form_urlencoded::Serializer::new(String::new())
            .append_pair("token", token)
            .finish();
        serde_json::to_string_pretty(&serde_json::json!({
            "mcpServers": {
                "ego-bridge": {
                    "url": format!("{endpoint}?{encoded}"),
                    "deferred": true
                }
            }
        }))
        .unwrap_or_default()
    });
    (kimi_json, generic_json, query_json)
}

const SETUP_TEMPLATE: &str = r#"<!doctype html>
<html lang="en">
<head>
  <meta charset="utf-8">
  <meta name="viewport" content="width=device-width, initial-scale=1">
  <title>ego-bridge setup</title>
  <style>
    :root { color-scheme: light dark; font-family: ui-sans-serif, system-ui, sans-serif; }
    body { max-width: 980px; margin: 2rem auto; padding: 0 1.25rem; line-height: 1.5; }
    h1, h2 { line-height: 1.2; }
    code, pre { font-family: ui-monospace, SFMono-Regular, Consolas, monospace; }
    code { overflow-wrap: anywhere; }
    .card { border: 1px solid #8886; border-radius: 10px; padding: 1rem; margin: 1rem 0; }
    .row { display: flex; gap: .75rem; align-items: center; flex-wrap: wrap; }
    pre { overflow-x: auto; padding: .75rem; border-radius: 8px; background: #8881; }
    button { cursor: pointer; border: 1px solid #8888; border-radius: 6px; padding: .35rem .65rem; background: transparent; color: inherit; }
    input { min-width: 14rem; padding: .35rem .5rem; border: 1px solid #8888; border-radius: 6px; background: transparent; color: inherit; }
    .warn { border-color: #d97706; }
    .muted { opacity: .75; }
  </style>
</head>
<body>
  <h1>ego-bridge setup</h1>
  <p>One host exposes an authenticated MCP endpoint and a versioned REST API. Both use the same runs, limits and artifacts. The MCP endpoint keeps the drop-in <code>ego-browser</code> client working; the REST API defaults to isolated workspace runs. See <a href="/docs">/docs</a> for the interactive API reference.</p>

  __EXPOSURE_NOTICE__

  __SCOPE_NOTICE__

  <section class="card">
    <h2>1. MCP endpoint</h2>
    <div class="row"><code id="endpoint">__ENDPOINT__</code><button data-copy="endpoint">Copy MCP URL</button></div>
    <p class="muted" id="token-status">__TOKEN_STATUS__</p>
    <div class="row">
      <label for="token-input">Fill the snippets with a token</label>
      <input id="token-input" type="password" autocomplete="off" spellcheck="false" placeholder="egb_... (kept in this page)">
      <button id="fill-token" type="button">Use token</button>
    </div>
    <p class="muted" id="token-note">A token in the URL fragment (<code>/setup#token=...</code>) is read by this page, never sent to the server, and removed from the address bar. Without a token the snippets keep the explicit <code>&lt;TOKEN&gt;</code> placeholder.</p>
  </section>

  <section class="card">
    <h2>2. Connect an agent</h2>
    <ol>
      <li>Open this page. The MCP URL above already points at this bridge.</li>
      <li>Authenticate or review the endpoint. Paste an admin token above if you want the settings form enabled.</li>
      <li>Copy the Kimi Code JSON, or the generic JSON when your client is not Kimi Code.</li>
      <li>Paste the <code>ego-bridge</code> entry into the agent's MCP config under <code>mcpServers</code>, or run Kimi's <code>/mcp-config</code> and choose HTTP.</li>
      <li>Reload the agent (restart it or use its MCP reload action), then call the <code>skill</code> tool once and follow the guide.</li>
    </ol>
    <p class="muted"><strong>Scope:</strong> MCP requires an <code>execute</code> or <code>admin</code> token. A <code>readonly</code> token can read the REST API but cannot use <code>/mcp</code> or create runs. The settings form requires <code>admin</code>.</p>
  </section>

  <section class="card">
    <h2>3. JSON for Kimi Code or a generic MCP client</h2>
    <p class="muted">Kimi Code accepts the optional <code>deferred</code> field. Generic Streamable HTTP clients usually need only <code>url</code> and <code>headers</code>; drop <code>deferred</code> if yours rejects it.</p>
    <div class="row"><strong>Kimi Code</strong><button data-copy="kimi-json">Copy Kimi JSON</button></div>
    <pre id="kimi-json" data-snippet>__KIMI_JSON__</pre>
    <div class="row"><strong>Generic MCP</strong><button data-copy="generic-json">Copy generic JSON</button></div>
    <pre id="generic-json" data-snippet>__GENERIC_JSON__</pre>
  </section>

  <section class="card">
    <h2>4. HTTP API</h2>
    <p>The REST API and MCP share one execution core, one concurrency limit, one timeout policy and the artifact store.</p>
    <div class="row">
      <a href="/docs">Interactive API docs (/docs)</a>
      <a href="/openapi.json">OpenAPI 3.1 (/openapi.json)</a>
      <a href="/v1/capabilities">Capabilities (/v1/capabilities)</a>
    </div>
  </section>

  <section class="card">
    <h2>5. Host settings</h2>
    <p>Listen address for the next server start. A CLI <code>--listen</code> value still overrides this file. The default is <code>0.0.0.0:8787</code>, which binds every IPv4 interface; use <code>127.0.0.1:8787</code> to keep it loopback-only.</p>
    <div class="row">
      <label for="listen">Listen</label>
      <input id="listen" value="__CONFIGURED_LISTEN__" spellcheck="false">
      <button id="save-listen" type="button">Save</button>
      <span id="settings-status" class="muted"></span>
    </div>
    <p class="muted">Restart the bridge after saving. Binding a non-loopback address exposes every matching interface; a token is equivalent to command execution on this host, and firewall, network-profile, or tunnel rules are your responsibility. Saving requires an <code>admin</code> token.</p>
  </section>

  __QUERY_SECTION__

  <script>
    let authToken = __TOKEN_LITERAL__;
    const serverToken = authToken;
    const isAdmin = __IS_ADMIN__;
    const tokenInput = document.getElementById('token-input');
    const tokenNote = document.getElementById('token-note');
    const tokenStatus = document.getElementById('token-status');
    const snippetToken = (token) => token || '<TOKEN>';
    function fillSnippets(token) {
      const value = snippetToken(token);
      for (const pre of document.querySelectorAll('pre[data-snippet]')) {
        pre.textContent = pre.textContent
          .replace(/Bearer [^"\\]+/g, () => `Bearer ${value}`);
      }
      if (token) {
        const encoded = encodeURIComponent(token);
        for (const pre of document.querySelectorAll('pre[id="query-json"]')) {
          pre.textContent = pre.textContent
            .replace(/([?&]token=)[^"&\\]+/g, (_match, prefix) => `${prefix}${encoded}`);
        }
        const queryEndpoint = document.getElementById('query-endpoint');
        if (queryEndpoint) {
          queryEndpoint.textContent = queryEndpoint.textContent
            .replace(/([?&]token=)[^&\s]+/, (_match, prefix) => `${prefix}${encoded}`);
        }
      }
    }
    async function copyText(text) {
      if (navigator.clipboard && window.isSecureContext) return navigator.clipboard.writeText(text);
      const area = document.createElement('textarea');
      area.value = text;
      document.body.appendChild(area);
      area.select();
      document.execCommand('copy');
      area.remove();
    }
    for (const button of document.querySelectorAll('button[data-copy]')) {
      button.addEventListener('click', async () => {
        const target = document.getElementById(button.dataset.copy);
        if (!target) return;
        await copyText(target.textContent);
        const old = button.textContent;
        button.textContent = 'Copied';
        setTimeout(() => { button.textContent = old; }, 1200);
      });
    }

    const saveListen = document.getElementById('save-listen');
    const listenInput = document.getElementById('listen');
    const settingsStatus = document.getElementById('settings-status');
    function refreshSettingsState() {
      if (!authToken) {
        saveListen.disabled = true;
        settingsStatus.textContent = 'Paste an admin token to edit settings.';
      } else {
        saveListen.disabled = false;
        settingsStatus.textContent = isAdmin && authToken === serverToken
          ? 'Admin token detected.'
          : 'Saving requires an admin-scope token; the server verifies it.';
      }
    }
    refreshSettingsState();

    function useToken(token, source) {
      const value = (token || '').trim();
      if (!value) {
        tokenNote.textContent = 'Paste a token first.';
        return;
      }
      authToken = value;
      fillSnippets(value);
      refreshSettingsState();
      tokenNote.textContent = source === 'fragment'
        ? 'Token loaded from the URL fragment. It was not sent to the server and has been removed from the address bar.'
        : 'The snippets use the token you pasted. It stays in this page.';
      if (tokenStatus) {
        tokenStatus.textContent = source === 'fragment'
          ? 'Token filled locally from the URL fragment; the snippets below use it.'
          : 'The snippets below use the token you entered in this page.';
      }
    }
    document.getElementById('fill-token').addEventListener('click', () => {
      const value = tokenInput.value.trim();
      useToken(value, 'manual');
      if (value) tokenInput.value = '';
    });
    if (location.hash.startsWith('#token=')) {
      let fragmentToken = '';
      try {
        fragmentToken = decodeURIComponent(location.hash.slice('#token='.length));
      } catch (_error) {
        fragmentToken = '';
      }
      history.replaceState(null, '', location.pathname + location.search);
      if (fragmentToken) useToken(fragmentToken, 'fragment');
    }
    saveListen.addEventListener('click', async () => {
      settingsStatus.textContent = 'Saving…';
      try {
        const response = await fetch('/setup/settings', {
          method: 'POST',
          headers: {
            'content-type': 'application/json',
            'authorization': `Bearer ${authToken}`,
          },
          body: JSON.stringify({ listen: listenInput.value.trim() }),
        });
        const result = await response.json().catch(() => ({}));
        if (!response.ok) throw new Error(result.error?.message || `HTTP ${response.status}`);
        settingsStatus.textContent = `Saved ${result.listen}; restart the bridge to apply.`;
      } catch (error) {
        settingsStatus.textContent = `Save failed: ${error.message}`;
      }
    });
  </script>
</body>
</html>
"#;

async fn setup_page(State(state): State<AppState>, request: Request) -> Response {
    let authenticated = setup_principal(&state, request.headers(), request.uri()).await;
    let (principal, token) = match authenticated {
        Some((principal, token)) => (Some(principal), Some(token)),
        None => (None, None),
    };
    let endpoint = format!("{}/mcp", request_origin(request.headers()));
    let configured_listen = config::load_settings(&state.auth.home)
        .unwrap_or_default()
        .listen;
    let exposure_notice = if configured_listen.ip().is_loopback() {
        String::new()
    } else if configured_listen.ip().is_unspecified() {
        format!(
            r#"<section class="card warn"><h2>Network exposure</h2><p>The saved listen address is <code>{}</code>, used on the next server start: it binds all interfaces. Any network that can route to this PC may try to connect, and a token is equivalent to command execution as this user. Restrict access with a firewall, a trusted private network, or a tunnel; a bound address is not automatically reachable or safe.</p></section>"#,
            html_escape(&configured_listen.to_string())
        )
    } else {
        format!(
            r#"<section class="card warn"><h2>Network exposure</h2><p>The saved listen address is <code>{}</code>, used on the next server start. It is not loopback, so other machines on that network may try to connect, and a token is equivalent to command execution as this user. Restrict access with a firewall, a trusted private network, or a tunnel; a bound address is not automatically reachable or safe.</p></section>"#,
            html_escape(&configured_listen.to_string())
        )
    };
    let (kimi_json, generic_json, query_json) =
        setup_json(&endpoint, token.as_deref(), state.auth.allow_query_token);
    let is_admin = principal
        .as_ref()
        .is_some_and(|principal| principal.scope >= crate::tokens::Scope::Admin);
    let token_status = if token.is_some() {
        "This request is authenticated, so the snippets include the presented token."
    } else if state.auth.allow_query_token {
        "Open this page as /setup?token=... or /setup#token=... to fill the token automatically. The fragment form is not sent to the server."
    } else {
        "Create a token with `ego-bridge token add <name>`, paste it above, or open /setup#token=... . Without a token the snippets keep the explicit <TOKEN> placeholder."
    };
    let scope_notice = match principal.as_ref() {
        Some(principal) if principal.scope == crate::tokens::Scope::ReadOnly => {
            r#"<section class="card warn"><h2>Token scope: readonly</h2><p>This token is authenticated with <strong>readonly</strong> scope. It can read capabilities, runs and artifacts, but it <strong>cannot use MCP</strong>, create/cancel runs, upload/delete artifacts, or change settings. Create an <code>execute</code> token for MCP.</p></section>"#.to_owned()
        }
        Some(principal) if principal.scope == crate::tokens::Scope::Execute => {
            r#"<section class="card"><h2>Token scope: execute</h2><p>This token can use MCP and manage runs/artifacts. The settings form requires a separate <code>admin</code> token.</p></section>"#.to_owned()
        }
        Some(_) => {
            r#"<section class="card"><h2>Token scope: admin</h2><p>This token can use MCP, manage runs/artifacts, and change settings.</p></section>"#.to_owned()
        }
        None => String::new(),
    };
    let query_section = query_json.map_or_else(String::new, |json| {
        let encoded = url::form_urlencoded::Serializer::new(String::new())
            .append_pair("token", token.as_deref().unwrap_or("<TOKEN>"))
            .finish();
        format!(
            r#"<section class="card warn">
    <h2>Query-token URL (opt-in)</h2>
    <p>Query-string tokens are enabled on this server. They can leak through proxy logs, shell history, and browser history.</p>
    <div class="row"><code id="query-endpoint">{}?{}</code><button data-copy="query-endpoint">Copy URL</button></div>
    <button data-copy="query-json">Copy JSON</button>
    <pre id="query-json">{}</pre>
  </section>"#,
            html_escape(&endpoint),
            html_escape(&encoded),
            html_escape(&json),
        )
    });
    let token_literal = serde_json::to_string(token.as_deref().unwrap_or(""))
        .unwrap_or_else(|_| "\"\"".to_owned())
        .replace('<', "\\u003c");
    let html = SETUP_TEMPLATE
        .replace("__EXPOSURE_NOTICE__", &exposure_notice)
        .replace("__SCOPE_NOTICE__", &scope_notice)
        .replace("__ENDPOINT__", &html_escape(&endpoint))
        .replace("__TOKEN_STATUS__", &html_escape(token_status))
        .replace(
            "__CONFIGURED_LISTEN__",
            &html_escape(&configured_listen.to_string()),
        )
        .replace("__TOKEN_LITERAL__", &token_literal)
        .replace("__IS_ADMIN__", if is_admin { "true" } else { "false" })
        .replace("__QUERY_SECTION__", &query_section)
        .replace("__KIMI_JSON__", &html_escape(&kimi_json))
        .replace("__GENERIC_JSON__", &html_escape(&generic_json));
    let mut response = Html(html).into_response();
    let headers = response.headers_mut();
    headers.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    headers.insert(
        header::REFERRER_POLICY,
        HeaderValue::from_static("no-referrer"),
    );
    headers.insert(
        header::X_CONTENT_TYPE_OPTIONS,
        HeaderValue::from_static("nosniff"),
    );
    headers.insert(
        header::CONTENT_SECURITY_POLICY,
        HeaderValue::from_static(
            "default-src 'none'; style-src 'unsafe-inline'; script-src 'unsafe-inline'; connect-src 'self'; base-uri 'none'; frame-ancestors 'none'",
        ),
    );
    response
}

async fn save_settings(
    State(state): State<AppState>,
    Extension(rid): Extension<RequestId>,
    headers: HeaderMap,
    uri: Uri,
    ApiJson(settings): ApiJson<config::HostSettings>,
) -> Result<Json<serde_json::Value>, ApiError> {
    require_admin(&state, &headers, &uri, &rid).await?;
    if settings.listen.port() == 0 {
        return Err(ApiError::bad_request(&rid, "listen port must not be 0"));
    }
    config::save_settings(&state.auth.home, &settings).map_err(|err| {
        tracing::error!(%err, "save host settings");
        ApiError::internal(&rid, "failed to save settings")
    })?;
    Ok(Json(serde_json::json!({
        "saved": true,
        "listen": settings.listen,
        "restart_required": true
    })))
}

pub fn routes() -> Router<AppState> {
    Router::new()
        .route("/setup", get(setup_page))
        .route("/setup/settings", post(save_settings))
}

#[cfg(test)]
mod tests {
    use super::request_origin;
    use axum::http::{HeaderMap, HeaderName, HeaderValue};

    #[test]
    fn request_origin_honours_forwarded_host_and_proto() {
        let mut headers = HeaderMap::new();
        headers.insert(
            HeaderName::from_static("x-forwarded-host"),
            HeaderValue::from_static("bridge.example.ts.net"),
        );
        headers.insert(
            HeaderName::from_static("x-forwarded-proto"),
            HeaderValue::from_static("https"),
        );
        assert_eq!(request_origin(&headers), "https://bridge.example.ts.net");
    }

    #[test]
    fn request_origin_falls_back_to_host() {
        let mut headers = HeaderMap::new();
        headers.insert(
            HeaderName::from_static("host"),
            HeaderValue::from_static("127.0.0.1:8787"),
        );
        assert_eq!(request_origin(&headers), "http://127.0.0.1:8787");
    }
}
