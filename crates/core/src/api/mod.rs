//! Локальный REST/MCP API для агентов и скриптов.
//! Listener всегда привязан к loopback; каждый вызов проходит capability-проверку и аудит.

use crate::backend::{OutgoingAttachment, OutgoingMessage};
use crate::{Core, Error, Result};
use axum::extract::rejection::JsonRejection;
use axum::extract::{DefaultBodyLimit, Path, Request, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Extension, Json, Router, middleware};
use base64::Engine as _;
use rand::Rng as _;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::Digest as _;
use std::collections::HashMap;
use std::sync::Arc;
use std::time::{Duration, Instant};

const MAX_API_REQUEST_BYTES: usize = 2 * 1024 * 1024;
const REQUESTS_PER_MINUTE: u16 = 120;
const SERVICE_REQUESTS_PER_MINUTE: u16 = 1200;
const RATE_WINDOW: Duration = Duration::from_secs(60);
const AUDIT_RETENTION: &str = "-30 days";

type AuditRow = (
    i64,
    Option<i64>,
    Option<String>,
    String,
    Option<String>,
    String,
);

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Capability {
    Read,
    Search,
    Send,
    Labels,
    Calendar,
    Network,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ApiClient {
    pub id: i64,
    pub name: String,
    pub caps: Vec<Capability>,
    pub created_at: String,
    pub last_used: Option<String>,
}

impl ApiClient {
    pub fn require(&self, cap: Capability) -> Result<()> {
        if self.caps.contains(&cap) {
            Ok(())
        } else {
            Err(Error::Forbidden(format!("{cap:?}")))
        }
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct CreatedApiClient {
    pub client: ApiClient,
    /// Показывается один раз. В SQLite не хранится.
    pub token: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct ApiAuditEntry {
    pub id: i64,
    pub client_id: Option<i64>,
    pub client_name: Option<String>,
    pub action: String,
    pub detail: Option<String>,
    pub at: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct McpTool {
    pub name: &'static str,
    pub description: &'static str,
    pub required_cap: Capability,
}

impl McpTool {
    fn authorize(&self, client: &ApiClient) -> Result<()> {
        client.require(self.required_cap)?;
        if self.name == "fetch_message_body" {
            client.require(Capability::Read)?;
        }
        Ok(())
    }
}

pub fn mcp_tools() -> Vec<McpTool> {
    use Capability::*;
    vec![
        McpTool {
            name: "search",
            description: "Поиск по почте",
            required_cap: Search,
        },
        McpTool {
            name: "get_message",
            description: "Прочитать сохранённое письмо",
            required_cap: Read,
        },
        McpTool {
            name: "fetch_message_body",
            description: "Загрузить письмо с почтового сервера и прочитать его",
            required_cap: Network,
        },
        McpTool {
            name: "list_folders",
            description: "Список папок аккаунта",
            required_cap: Read,
        },
        McpTool {
            name: "list_messages",
            description: "Список писем папки",
            required_cap: Read,
        },
        McpTool {
            name: "send",
            description: "Отправить письмо",
            required_cap: Send,
        },
        McpTool {
            name: "label",
            description: "Поставить или снять метку",
            required_cap: Labels,
        },
        McpTool {
            name: "list_events",
            description: "События календаря",
            required_cap: Calendar,
        },
        McpTool {
            name: "list_contacts",
            description: "Контакты",
            required_cap: Read,
        },
    ]
}

pub(crate) fn token_hash(token: &str) -> String {
    sha2::Sha256::digest(token.as_bytes())
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

fn parse_caps(serialized: &str) -> Result<Vec<Capability>> {
    Ok(serde_json::from_str(serialized)?)
}

pub async fn list_clients(core: &Core) -> Result<Vec<ApiClient>> {
    let rows: Vec<(i64, String, String, String, Option<String>)> = sqlx::query_as(
        "SELECT id, name, caps, created_at, last_used FROM api_clients ORDER BY name, id",
    )
    .fetch_all(&core.db.pool)
    .await?;
    rows.into_iter()
        .map(|(id, name, caps, created_at, last_used)| {
            Ok(ApiClient {
                id,
                name,
                caps: parse_caps(&caps)?,
                created_at,
                last_used,
            })
        })
        .collect()
}

pub async fn create_client(
    core: &Core,
    name: &str,
    caps: Vec<Capability>,
) -> Result<CreatedApiClient> {
    let name = name.trim();
    if name.is_empty() {
        return Err(Error::AccountConfig("имя API-клиента не указано".into()));
    }
    if caps.is_empty() {
        return Err(Error::AccountConfig(
            "API-клиенту не выдано ни одного права".into(),
        ));
    }
    let mut bytes = [0_u8; 32];
    rand::rng().fill_bytes(&mut bytes);
    let token = format!(
        "tm_{}",
        base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(bytes)
    );
    bytes.fill(0);
    let token_ref = format!("api-token:{}", uuid::Uuid::new_v4());
    let entry = keyring::Entry::new("truemail", &token_ref)
        .map_err(|error| Error::Keyring(error.to_string()))?;
    entry
        .set_password(&token)
        .map_err(|error| Error::Keyring(error.to_string()))?;
    let inserted = sqlx::query(
        "INSERT INTO api_clients(name, token_ref, token_hash, caps) VALUES(?, ?, ?, ?)",
    )
    .bind(name)
    .bind(&token_ref)
    .bind(token_hash(&token))
    .bind(serde_json::to_string(&caps)?)
    .execute(&core.db.write_pool)
    .await;
    let id = match inserted {
        Ok(result) => result.last_insert_rowid(),
        Err(error) => {
            let _ = entry.delete_credential();
            return Err(error.into());
        }
    };
    let client = list_clients(core)
        .await?
        .into_iter()
        .find(|client| client.id == id)
        .ok_or_else(|| Error::Other("созданный API-клиент не найден".into()))?;
    Ok(CreatedApiClient { client, token })
}

pub async fn revoke_client(core: &Core, client_id: i64) -> Result<bool> {
    let row: Option<(String,)> = sqlx::query_as("SELECT token_ref FROM api_clients WHERE id=?")
        .bind(client_id)
        .fetch_optional(&core.db.pool)
        .await?;
    let Some((token_ref,)) = row else {
        return Ok(false);
    };
    sqlx::query("DELETE FROM api_clients WHERE id=?")
        .bind(client_id)
        .execute(&core.db.write_pool)
        .await?;
    if let Ok(entry) = keyring::Entry::new("truemail", &token_ref) {
        let _ = entry.delete_credential();
    }
    Ok(true)
}

pub async fn list_audit(core: &Core, limit: i64) -> Result<Vec<ApiAuditEntry>> {
    let rows: Vec<AuditRow> = sqlx::query_as(
        "SELECT a.id, a.client_id, c.name, a.action, a.detail, a.at
             FROM api_audit a LEFT JOIN api_clients c ON c.id=a.client_id
             WHERE a.at >= datetime('now', ?)
             ORDER BY a.id DESC LIMIT ?",
    )
    .bind(AUDIT_RETENTION)
    .bind(limit.clamp(1, 500))
    .fetch_all(&core.db.pool)
    .await?;
    Ok(rows
        .into_iter()
        .map(
            |(id, client_id, client_name, action, detail, at)| ApiAuditEntry {
                id,
                client_id,
                client_name,
                action,
                detail,
                at,
            },
        )
        .collect())
}

pub async fn clear_audit(core: &Core) -> Result<u64> {
    Ok(sqlx::query("DELETE FROM api_audit")
        .execute(&core.db.write_pool)
        .await?
        .rows_affected())
}

pub async fn prune_audit(core: &Core) -> Result<u64> {
    Ok(
        sqlx::query("DELETE FROM api_audit WHERE at < datetime('now', ?)")
            .bind(AUDIT_RETENTION)
            .execute(&core.db.write_pool)
            .await?
            .rows_affected(),
    )
}

async fn maintain_audit(core: &Core) {
    loop {
        if let Err(error) = prune_audit(core).await {
            tracing::warn!(
                code = error.code(),
                "не удалось удалить старые записи журнала API"
            );
        }
        tokio::time::sleep(Duration::from_secs(24 * 60 * 60)).await;
    }
}

struct AuthenticatedClient {
    profile: ApiClient,
    token_fingerprint: String,
}

async fn authenticate(core: &Core, token: &str) -> Result<AuthenticatedClient> {
    let token_fingerprint = token_hash(token);
    let row: Option<(i64, String, String, String, Option<String>)> = sqlx::query_as(
        "SELECT id,name,caps,created_at,last_used FROM api_clients WHERE token_hash=?",
    )
    .bind(&token_fingerprint)
    .fetch_optional(&core.db.pool)
    .await?;
    let Some((id, name, caps, created_at, last_used)) = row else {
        return Err(Error::Forbidden("действительный API-токен".into()));
    };
    Ok(AuthenticatedClient {
        profile: ApiClient {
            id,
            name,
            caps: parse_caps(&caps)?,
            created_at,
            last_used,
        },
        token_fingerprint,
    })
}

async fn audit(
    core: &Core,
    client_id: Option<i64>,
    action: &str,
    detail: &Value,
) -> std::result::Result<i64, HttpError> {
    sqlx::query_scalar(
        "INSERT INTO api_audit(client_id, action, detail) VALUES(?, ?, ?) RETURNING id",
    )
    .bind(client_id)
    .bind(action)
    .bind(detail.to_string())
    .fetch_one(&core.db.write_pool)
    .await
    .map_err(|_| HttpError::audit_unavailable())
}

async fn audit_rejection(
    core: &Core,
    client_id: Option<i64>,
    action: &str,
    error: HttpError,
) -> HttpError {
    match audit(core, client_id, action, &json!({"code": error.code})).await {
        Ok(_) => error,
        Err(audit_error) => audit_error,
    }
}

#[derive(Debug, Deserialize)]
struct ApiSendInput {
    account_id: i64,
    request_key: Option<String>,
    #[serde(default)]
    to: Vec<String>,
    #[serde(default)]
    cc: Vec<String>,
    #[serde(default)]
    bcc: Vec<String>,
    #[serde(default)]
    subject: String,
    #[serde(default)]
    body_text: String,
    body_html: Option<String>,
    #[serde(default)]
    attachments: Vec<OutgoingAttachment>,
}

fn send_request_key(client: &AuthenticatedClient, account_id: i64, key: &str) -> Result<String> {
    if key.is_empty()
        || key.len() > 128
        || !key
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || b"._-".contains(&byte))
    {
        return Err(Error::AccountConfig(
            "request_key должен содержать от 1 до 128 латинских букв, цифр или знаков ._-".into(),
        ));
    }
    // Номер API-клиента SQLite может использовать заново после его удаления.
    // Область ключа принадлежит конкретному токену и почтовому ящику.
    Ok(format!(
        "api:{}",
        token_hash(&format!("{}:{account_id}:{key}", client.token_fingerprint))
    ))
}

async fn execute_tool(
    core: &Core,
    client: &AuthenticatedClient,
    name: &str,
    arguments: Value,
) -> Result<Value> {
    match name {
        "search" => {
            let query = arguments
                .get("query")
                .and_then(Value::as_str)
                .ok_or_else(|| Error::AccountConfig("query не указан".into()))?;
            let limit = arguments
                .get("limit")
                .and_then(Value::as_i64)
                .unwrap_or(50)
                .clamp(1, 500);
            if query.trim().is_empty() {
                return Ok(json!([]));
            }
            Ok(serde_json::to_value(
                crate::search::find_messages(core, query, limit as usize, false).await?,
            )?)
        }
        "get_message" => {
            let id = required_i64(&arguments, "message_id")?;
            Ok(serde_json::to_value(
                core.db.get_message_for_display(id).await?,
            )?)
        }
        "fetch_message_body" => {
            let id = required_i64(&arguments, "message_id")?;
            core.accounts.ensure_message_raw(id).await?;
            Ok(serde_json::to_value(
                core.db.get_message_for_display(id).await?,
            )?)
        }
        "list_folders" => {
            let account_id = required_i64(&arguments, "account_id")?;
            require_api_account(core, account_id).await?;
            let (limit, offset) = list_bounds(&arguments, -1);
            Ok(serde_json::to_value(
                core.db
                    .list_folders_slice(account_id, limit, offset)
                    .await?,
            )?)
        }
        "list_messages" => {
            let folder_id = required_i64(&arguments, "folder_id")?;
            core.db.folder(folder_id).await?;
            let (limit, offset) = list_bounds(&arguments, 100);
            Ok(serde_json::to_value(
                core.db
                    .list_messages_slice(folder_id, limit, offset)
                    .await?,
            )?)
        }
        "send" => {
            let input: ApiSendInput = serde_json::from_value(arguments)?;
            require_api_account(core, input.account_id).await?;
            let request_key = input
                .request_key
                .as_deref()
                .map(|key| send_request_key(client, input.account_id, key))
                .transpose()?;
            // specs/undo-send.md, S-059: внешний клиент получает номер
            // созданной операции, а не обещание состоявшейся отправки: письмо
            // принято в очередь и уйдёт по её правилам.
            let queued = core
                .accounts
                .queue_outgoing(
                    input.account_id,
                    OutgoingMessage {
                        from: String::new(),
                        to: input.to,
                        cc: input.cc,
                        bcc: input.bcc,
                        subject: input.subject,
                        body_text: input.body_text,
                        body_html: input.body_html,
                        attachments: input.attachments,
                        ..Default::default()
                    },
                    crate::model::SEND_ORIGIN_EXTERNAL,
                    request_key,
                )
                .await?;
            Ok(json!({
                "queued": !queued.operation_removed,
                "operation_id": queued.operation_id,
                "status": queued.status,
                "duplicate": queued.duplicate,
                "operation_removed": queued.operation_removed,
            }))
        }
        "label" => {
            let message_id = required_i64(&arguments, "message_id")?;
            let label_id = required_i64(&arguments, "label_id")?;
            sqlx::query_scalar::<_, i64>("SELECT id FROM messages WHERE id=?")
                .bind(message_id)
                .fetch_one(&core.db.pool)
                .await?;
            sqlx::query_scalar::<_, i64>("SELECT id FROM labels WHERE id=?")
                .bind(label_id)
                .fetch_one(&core.db.pool)
                .await?;
            let on = arguments.get("on").and_then(Value::as_bool).unwrap_or(true);
            core.db
                .toggle_message_label(message_id, label_id, on)
                .await?;
            Ok(json!({"updated": true}))
        }
        "list_events" => {
            let (limit, offset) = list_bounds(&arguments, -1);
            let (calendars, events) = core
                .db
                .list_calendars_and_event_slice(limit, offset)
                .await?;
            Ok(json!({"calendars": calendars, "events": events}))
        }
        "list_contacts" => {
            let query = arguments.get("query").and_then(Value::as_str);
            let (limit, offset) = list_bounds(&arguments, -1);
            Ok(serde_json::to_value(
                core.db.list_contacts_slice(query, limit, offset).await?,
            )?)
        }
        _ => Err(Error::AccountConfig(format!(
            "неизвестный инструмент: {name}"
        ))),
    }
}

fn list_bounds(arguments: &Value, full_list_limit: i64) -> (i64, i64) {
    let offset = arguments["offset"].as_i64();
    let limit = arguments["limit"]
        .as_i64()
        .map(|limit| limit.clamp(1, 1000));
    (
        limit.unwrap_or(if offset.is_some() {
            100
        } else {
            full_list_limit
        }),
        offset.unwrap_or_default(),
    )
}

fn required_i64(arguments: &Value, key: &str) -> Result<i64> {
    arguments
        .get(key)
        .and_then(Value::as_i64)
        .ok_or_else(|| Error::AccountConfig(format!("{key} не указан")))
}

async fn require_api_account(core: &Core, account_id: i64) -> Result<()> {
    sqlx::query_scalar::<_, i64>("SELECT id FROM accounts WHERE id=?")
        .bind(account_id)
        .fetch_one(&core.db.pool)
        .await?;
    Ok(())
}

fn resolve_tool(name: &str, arguments: &Value) -> std::result::Result<McpTool, HttpError> {
    let definition = mcp_tools()
        .into_iter()
        .find(|tool| tool.name == name)
        .ok_or_else(|| {
            HttpError::new(
                StatusCode::NOT_FOUND,
                "tool_not_found",
                "Инструмент не найден",
            )
        })?;
    if !matches_schema(arguments, &tool_schema(name)) {
        return Err(HttpError::new(
            StatusCode::BAD_REQUEST,
            "invalid_arguments",
            "Параметры инструмента не соответствуют схеме",
        ));
    }
    Ok(definition)
}

fn matches_schema(value: &Value, schema: &Value) -> bool {
    let matches_type = |name| match name {
        "object" => value.is_object(),
        "array" => value.is_array(),
        "string" => value.is_string(),
        "integer" => value.as_i64().is_some(),
        "boolean" => value.is_boolean(),
        "null" => value.is_null(),
        _ => false,
    };
    let kind = &schema["type"];
    if let Some(name) = kind.as_str()
        && !matches_type(name)
    {
        return false;
    }
    if let Some(names) = kind.as_array()
        && !names.iter().filter_map(Value::as_str).any(matches_type)
    {
        return false;
    }
    if let Some(object) = value.as_object() {
        if schema["required"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
            .any(|key| !object.contains_key(key))
        {
            return false;
        }
        if let Some(properties) = schema["properties"].as_object() {
            return properties.iter().all(|(key, rule)| {
                object
                    .get(key)
                    .is_none_or(|value| matches_schema(value, rule))
            });
        }
    }
    if let Some(items) = value.as_array()
        && schema.get("items").is_some()
    {
        return items
            .iter()
            .all(|item| matches_schema(item, &schema["items"]));
    }
    if let Some(integer) = value.as_i64() {
        return schema["minimum"].as_i64().is_none_or(|min| integer >= min)
            && schema["maximum"].as_i64().is_none_or(|max| integer <= max);
    }
    true
}

async fn call_authorized(
    core: &Core,
    client: &AuthenticatedClient,
    definition: &McpTool,
    arguments: Value,
) -> std::result::Result<Value, HttpError> {
    let name = definition.name;
    let client_id = Some(client.profile.id);
    if let Err(error) = definition.authorize(&client.profile) {
        return Err(audit_rejection(
            core,
            client_id,
            &format!("tool:{name}:denied"),
            HttpError::from(error),
        )
        .await);
    }
    let started = json!({"request": rand::random::<u128>().to_string()});
    let audit_id = audit(core, client_id, &format!("tool:{name}:started"), &started).await?;
    let result = execute_tool(core, client, name, arguments)
        .await
        .map_err(HttpError::from);
    let (suffix, detail) = match &result {
        Ok(_) => ("ok", json!({"status": "ok"})),
        Err(error) => ("error", json!({"code": error.code})),
    };
    // Очистка журнала во время выполнения может освободить номер строки.
    // Обновляем только запись этого запроса и сохраняем фактический ответ,
    // чтобы клиент не повторил уже выполненную операцию после сбоя журнала.
    if sqlx::query("UPDATE api_audit SET action=?, detail=? WHERE id=? AND detail=?")
        .bind(format!("tool:{name}:{suffix}"))
        .bind(detail.to_string())
        .bind(audit_id)
        .bind(started.to_string())
        .execute(&core.db.write_pool)
        .await
        .is_err()
    {
        tracing::warn!(
            tool = name,
            "не удалось записать итог запроса локального API"
        );
    }
    result
}

#[derive(Clone)]
struct ApiState {
    core: Arc<Core>,
    rates: Arc<std::sync::Mutex<RequestRates>>,
}

struct RequestRates {
    last_cleanup: Instant,
    service: (Instant, u16),
    auth_audit: (Instant, u16),
    clients: HashMap<String, (Instant, u16)>,
}

impl RequestRates {
    fn check(&mut self, fingerprint: &str, now: Instant) -> std::result::Result<(), u64> {
        if now.duration_since(self.last_cleanup) >= RATE_WINDOW {
            self.clients
                .retain(|_, (start, _)| now.duration_since(*start) < RATE_WINDOW);
            self.last_cleanup = now;
        }
        let client = self
            .clients
            .entry(fingerprint.to_owned())
            .or_insert((now, 0));
        Self::apply_window(client, now, REQUESTS_PER_MINUTE)
    }

    fn check_service(&mut self, now: Instant) -> std::result::Result<(), u64> {
        Self::apply_window(&mut self.service, now, SERVICE_REQUESTS_PER_MINUTE)
    }

    fn apply_window(
        (start, count): &mut (Instant, u16),
        now: Instant,
        limit: u16,
    ) -> std::result::Result<(), u64> {
        let elapsed = now.duration_since(*start);
        if elapsed >= RATE_WINDOW {
            (*start, *count) = (now, 0);
        } else if *count >= limit {
            let remaining = RATE_WINDOW - elapsed;
            return Err(remaining.as_secs() + u64::from(remaining.subsec_nanos() > 0));
        }
        *count += 1;
        Ok(())
    }
}

async fn authorize_api_request(
    State(state): State<ApiState>,
    mut request: Request,
    next: middleware::Next,
) -> std::result::Result<Response, HttpError> {
    let client = client_from_headers(&state, request.headers()).await?;
    let allowed = {
        let mut rates = state.rates.lock().map_err(|_| HttpError::internal())?;
        let now = Instant::now();
        rates
            .check(&client.token_fingerprint, now)
            .and_then(|()| rates.check_service(now))
    };
    if let Err(seconds) = allowed {
        let error = HttpError::rate_limited(seconds);
        return Err(
            audit_rejection(&state.core, Some(client.profile.id), "rate:denied", error).await,
        );
    }
    let updated =
        sqlx::query("UPDATE api_clients SET last_used=datetime('now') WHERE id=? AND token_hash=?")
            .bind(client.profile.id)
            .bind(&client.token_fingerprint)
            .execute(&state.core.db.write_pool)
            .await
            .map_err(Error::from)?;
    if updated.rows_affected() != 1 {
        return Err(HttpError::new(
            StatusCode::UNAUTHORIZED,
            "invalid_token",
            "API-токен недействителен или отозван",
        ));
    }
    request.extensions_mut().insert(Arc::new(client));
    Ok(next.run(request).await)
}

pub struct RunningApiServer {
    pub port: u16,
    binding: std::net::TcpListener,
    shutdown: tokio::sync::oneshot::Sender<()>,
    task: tokio::task::JoinHandle<()>,
}

impl RunningApiServer {
    /// Зарезервировать тот же сокет до остановки обработчиков старого архива.
    pub fn reserve_for_storage_move(&self) -> Result<PreparedApiServer> {
        PreparedApiServer::with_binding(self.binding.try_clone()?)
    }

    pub async fn stop(self) {
        let _ = self.shutdown.send(());
        if let Err(error) = self.task.await {
            tracing::warn!(%error, "не удалось дождаться остановки локального API");
        }
    }
}

/// Порт уже занят приложением, а запросы начнут обрабатываться после открытия ядра.
pub struct PreparedApiServer {
    listener: tokio::net::TcpListener,
    binding: std::net::TcpListener,
    port: u16,
}

impl PreparedApiServer {
    fn with_binding(binding: std::net::TcpListener) -> Result<Self> {
        let port = binding.local_addr()?.port();
        let listener = tokio::net::TcpListener::from_std(binding.try_clone()?)?;
        Ok(Self {
            listener,
            binding,
            port,
        })
    }

    pub fn port(&self) -> u16 {
        self.port
    }

    pub fn start(self, core: Arc<Core>) -> RunningApiServer {
        let Self {
            listener,
            binding,
            port,
        } = self;
        let state = ApiState {
            core: core.clone(),
            rates: Arc::new(std::sync::Mutex::new(RequestRates {
                last_cleanup: Instant::now(),
                service: (Instant::now(), 0),
                auth_audit: (Instant::now(), 0),
                clients: HashMap::new(),
            })),
        };
        let router = Router::new()
            .route("/v1/tools", get(rest_tools))
            .route("/v1/tools/{name}", post(rest_call))
            .route("/mcp", post(mcp))
            .route_layer(middleware::from_fn_with_state(
                state.clone(),
                authorize_api_request,
            ))
            .layer(DefaultBodyLimit::max(MAX_API_REQUEST_BYTES))
            .route("/health", get(health))
            .with_state(state);
        let (shutdown, shutdown_rx) = tokio::sync::oneshot::channel();
        let task = tokio::spawn(async move {
            let server = axum::serve(listener, router).with_graceful_shutdown(async {
                let _ = shutdown_rx.await;
            });
            tokio::select! {
                result = std::future::IntoFuture::into_future(server) => {
                    if let Err(error) = result {
                        tracing::error!(%error, "локальный API остановлен с ошибкой");
                    }
                }
                () = maintain_audit(&core) => {}
            }
        });
        RunningApiServer {
            port,
            binding,
            shutdown,
            task,
        }
    }
}

pub async fn prepare_server(port: u16) -> Result<PreparedApiServer> {
    let binding = tokio::net::TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, port))
        .await?
        .into_std()?;
    PreparedApiServer::with_binding(binding)
}

pub async fn start_server(core: Arc<Core>, port: u16) -> Result<RunningApiServer> {
    Ok(prepare_server(port).await?.start(core))
}

async fn health() -> Json<Value> {
    Json(json!({"status": "ok", "service": "truemail"}))
}

async fn rest_tools(
    State(state): State<ApiState>,
    Extension(client): Extension<Arc<AuthenticatedClient>>,
) -> std::result::Result<Json<Value>, HttpError> {
    let tools = permitted_tools(&client)
        .map(|tool| {
            json!({"name": tool.name, "description": tool.description,
            "required_cap": tool.required_cap, "inputSchema": tool_schema(tool.name)})
        })
        .collect::<Vec<_>>();
    audit(
        &state.core,
        Some(client.profile.id),
        "tools:list:ok",
        &json!({"count": tools.len()}),
    )
    .await?;
    Ok(Json(json!({"tools": tools})))
}

async fn rest_call(
    State(state): State<ApiState>,
    Path(name): Path<String>,
    Extension(client): Extension<Arc<AuthenticatedClient>>,
    arguments: std::result::Result<Json<Value>, JsonRejection>,
) -> std::result::Result<Json<Value>, HttpError> {
    let Json(arguments) = match arguments {
        Ok(arguments) => arguments,
        Err(error) => {
            return Err(audit_rejection(
                &state.core,
                Some(client.profile.id),
                "rest:denied",
                HttpError::json_rejection(&error),
            )
            .await);
        }
    };
    let definition = match resolve_tool(&name, &arguments) {
        Ok(definition) => definition,
        Err(error) => {
            let error =
                audit_rejection(&state.core, Some(client.profile.id), "tool:denied", error).await;
            return Err(error);
        }
    };
    Ok(Json(
        call_authorized(&state.core, &client, &definition, arguments).await?,
    ))
}

async fn mcp(
    State(state): State<ApiState>,
    Extension(client): Extension<Arc<AuthenticatedClient>>,
    request: std::result::Result<Json<Value>, JsonRejection>,
) -> std::result::Result<Response, HttpError> {
    let client_id = Some(client.profile.id);
    let Json(request) = match request {
        Ok(request) => request,
        Err(error) => {
            let failure = HttpError::json_rejection(&error);
            audit(
                &state.core,
                client_id,
                "mcp:denied",
                &json!({"code":failure.code}),
            )
            .await?;
            return Ok(rpc_error(
                failure.status,
                Value::Null,
                -32700,
                "Не удалось разобрать JSON",
            ));
        }
    };
    let id = request.get("id").cloned().unwrap_or(Value::Null);
    let valid_id = id.is_number() || id.is_string() || id.is_null();
    let method = request.get("method").and_then(Value::as_str);
    if !valid_id || method.is_none() || request["jsonrpc"].as_str() != Some("2.0") {
        audit(
            &state.core,
            client_id,
            "mcp:denied",
            &json!({"code":"invalid_request"}),
        )
        .await?;
        return Ok(rpc_error(
            StatusCode::BAD_REQUEST,
            if valid_id { id } else { Value::Null },
            -32600,
            "Неверный запрос JSON-RPC",
        ));
    }
    if request.get("id").is_none() {
        audit(
            &state.core,
            client_id,
            "mcp:notification:accepted",
            &json!({"status":"accepted"}),
        )
        .await?;
        return Ok(StatusCode::ACCEPTED.into_response());
    }
    let method = method.expect("метод проверен");
    let result = match method {
        "initialize" => {
            audit(
                &state.core,
                client_id,
                "mcp:initialize:ok",
                &json!({"status":"ok"}),
            )
            .await?;
            json!({
                "protocolVersion": "2025-03-26",
                "capabilities": {"tools": {"listChanged": false}},
                "serverInfo": {"name": "truemail", "version": env!("CARGO_PKG_VERSION")}
            })
        }
        "ping" => {
            audit(
                &state.core,
                client_id,
                "mcp:ping:ok",
                &json!({"status":"ok"}),
            )
            .await?;
            json!({})
        }
        "tools/list" => {
            let tools = permitted_tools(&client)
                .map(|tool| json!({"name": tool.name, "description": tool.description, "inputSchema": tool_schema(tool.name)}))
                .collect::<Vec<_>>();
            audit(
                &state.core,
                client_id,
                "tools:list:ok",
                &json!({"count":tools.len()}),
            )
            .await?;
            json!({"tools": tools})
        }
        "tools/call" => {
            let Some(name) = request["params"]["name"].as_str() else {
                audit(
                    &state.core,
                    client_id,
                    "tool:denied",
                    &json!({"code":"invalid_arguments"}),
                )
                .await?;
                return Ok(rpc_error(
                    StatusCode::OK,
                    id,
                    -32602,
                    "Не указано имя инструмента",
                ));
            };
            let arguments = request["params"]
                .get("arguments")
                .cloned()
                .unwrap_or_else(|| json!({}));
            let definition = match resolve_tool(name, &arguments) {
                Ok(definition) => definition,
                Err(error) => {
                    audit(
                        &state.core,
                        client_id,
                        "tool:denied",
                        &json!({"code":error.code}),
                    )
                    .await?;
                    return Ok(rpc_error(StatusCode::OK, id, -32602, &error.message));
                }
            };
            match call_authorized(&state.core, &client, &definition, arguments).await {
                Ok(output) => {
                    json!({"content": [{"type": "text", "text": serde_json::to_string_pretty(&output)?}], "structuredContent": output, "isError": false})
                }
                Err(error) => {
                    json!({"content": [{"type": "text", "text": error.message}], "structuredContent":{"code":error.code}, "isError": true})
                }
            }
        }
        _ => {
            audit(
                &state.core,
                client_id,
                "mcp:denied",
                &json!({"code":"method_not_found"}),
            )
            .await?;
            return Ok(rpc_error(StatusCode::OK, id, -32601, "Метод MCP не найден"));
        }
    };
    Ok(Json(json!({"jsonrpc": "2.0", "id": id, "result": result})).into_response())
}

fn permitted_tools(client: &AuthenticatedClient) -> impl Iterator<Item = McpTool> + '_ {
    mcp_tools()
        .into_iter()
        .filter(|tool| tool.authorize(&client.profile).is_ok())
}

fn rpc_error(status: StatusCode, id: Value, code: i32, message: &str) -> Response {
    (
        status,
        Json(json!({"jsonrpc":"2.0", "id":id, "error":{"code":code, "message":message}})),
    )
        .into_response()
}

fn tool_schema(name: &str) -> Value {
    match name {
        "search" => {
            json!({"type":"object","properties":{"query":{"type":"string"},"limit":{"type":["integer","null"]}},"required":["query"]})
        }
        "get_message" | "fetch_message_body" => {
            json!({"type":"object","properties":{"message_id":{"type":"integer"}},"required":["message_id"]})
        }
        "list_folders" => schema_with_page(
            json!({"type":"object","properties":{"account_id":{"type":"integer"}},"required":["account_id"]}),
        ),
        "list_messages" => schema_with_page(
            json!({"type":"object","properties":{"folder_id":{"type":"integer"}},"required":["folder_id"]}),
        ),
        "send" => {
            json!({"type":"object","required":["account_id"],"properties":{
                "account_id":{"type":"integer"},"to":{"type":"array","items":{"type":"string"}},
                "cc":{"type":"array","items":{"type":"string"}},"bcc":{"type":"array","items":{"type":"string"}},
                "subject":{"type":"string"},"body_text":{"type":"string"},"body_html":{"type":["string","null"]},
                "request_key":{"type":["string","null"],"minLength":1,"maxLength":128,"pattern":"^[A-Za-z0-9._-]+$"},
                "attachments":{"type":"array","items":{"type":"object","required":["filename","mime_type","data"],
                    "properties":{"filename":{"type":"string"},"mime_type":{"type":"string"},
                        "data":{"type":"array","items":{"type":"integer","minimum":0,"maximum":255}}}}}
            }})
        }
        "label" => {
            json!({"type":"object","properties":{"message_id":{"type":"integer"},"label_id":{"type":"integer"},"on":{"type":["boolean","null"]}},"required":["message_id","label_id"]})
        }
        "list_contacts" => schema_with_page(
            json!({"type":"object","properties":{"query":{"type":["string","null"]}}}),
        ),
        "list_events" => schema_with_page(json!({"type":"object","properties":{}})),
        _ => json!({"type":"object","properties":{}}),
    }
}

fn schema_with_page(mut schema: Value) -> Value {
    schema["properties"]["limit"] = json!({"type":["integer","null"]});
    schema["properties"]["offset"] = json!({"type":["integer","null"],"minimum":0});
    schema
}

async fn client_from_headers(
    state: &ApiState,
    headers: &HeaderMap,
) -> std::result::Result<AuthenticatedClient, HttpError> {
    match verify_client(&state.core, headers).await {
        Ok(client) => Ok(client),
        Err(error) => {
            let log = RequestRates::apply_window(
                &mut state
                    .rates
                    .lock()
                    .map_err(|_| HttpError::internal())?
                    .auth_audit,
                Instant::now(),
                SERVICE_REQUESTS_PER_MINUTE,
            )
            .is_ok();
            if log {
                Err(audit_rejection(&state.core, None, "auth:denied", error).await)
            } else {
                Err(error)
            }
        }
    }
}

async fn verify_client(
    core: &Core,
    headers: &HeaderMap,
) -> std::result::Result<AuthenticatedClient, HttpError> {
    let mut origins = headers.get_all(axum::http::header::ORIGIN).iter();
    if let Some(value) = origins.next()
        && (origins.next().is_some()
            || !value.to_str().ok().is_some_and(|origin| {
                crate::service_url::parse(origin).is_ok_and(|url| {
                    crate::service_url::is_loopback(&url)
                        && origin == url.origin().ascii_serialization()
                })
            }))
    {
        return Err(HttpError::new(
            StatusCode::FORBIDDEN,
            "invalid_origin",
            "API доступен только локальным приложениям",
        ));
    }
    let token = headers
        .get(axum::http::header::AUTHORIZATION)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.strip_prefix("Bearer "))
        .filter(|value| !value.is_empty())
        .ok_or_else(|| {
            HttpError::new(
                StatusCode::UNAUTHORIZED,
                "missing_token",
                "Укажите ключ API",
            )
        })?;
    match authenticate(core, token).await {
        Ok(client) => Ok(client),
        Err(Error::Forbidden(_)) => Err(HttpError::new(
            StatusCode::UNAUTHORIZED,
            "invalid_token",
            "API-токен недействителен или отозван",
        )),
        Err(error) => Err(HttpError::from(error)),
    }
}

struct HttpError {
    status: StatusCode,
    code: &'static str,
    message: String,
    retry_after: Option<u64>,
}

impl HttpError {
    fn new(status: StatusCode, code: &'static str, message: impl Into<String>) -> Self {
        Self {
            status,
            code,
            message: message.into(),
            retry_after: None,
        }
    }

    fn audit_unavailable() -> Self {
        Self::new(
            StatusCode::SERVICE_UNAVAILABLE,
            "audit_unavailable",
            "Журнал доступа API недоступен",
        )
    }

    fn internal() -> Self {
        Self::new(
            StatusCode::INTERNAL_SERVER_ERROR,
            "internal",
            "Не удалось выполнить операцию",
        )
    }

    fn rate_limited(seconds: u64) -> Self {
        let mut error = Self::new(
            StatusCode::TOO_MANY_REQUESTS,
            "rate_limited",
            "Повторите запрос позже",
        );
        error.retry_after = Some(seconds);
        error
    }

    fn json_rejection(error: &JsonRejection) -> Self {
        if error.status() == StatusCode::PAYLOAD_TOO_LARGE {
            return Self::new(
                error.status(),
                "request_too_large",
                "Запрос превышает допустимый размер",
            );
        }
        Self::new(
            error.status(),
            "invalid_json",
            "Не удалось прочитать параметры JSON",
        )
    }
}

impl From<Error> for HttpError {
    fn from(error: Error) -> Self {
        match error {
            Error::MessageNotFound | Error::Db(sqlx::Error::RowNotFound) => {
                Self::new(StatusCode::NOT_FOUND, "not_found", "Запись не найдена")
            }
            Error::Forbidden(_) => Self::new(
                StatusCode::FORBIDDEN,
                "forbidden",
                "Ключ API не разрешает эту операцию",
            ),
            Error::RateLimited { .. } => Self::new(
                StatusCode::TOO_MANY_REQUESTS,
                "rate_limited",
                "Повторите запрос позже",
            ),
            Error::AccountConfig(_) => Self::new(
                StatusCode::BAD_REQUEST,
                "invalid_input",
                "Проверьте параметры запроса и настройки почтового ящика",
            ),
            Error::Json(_) => Self::new(
                StatusCode::BAD_REQUEST,
                "invalid_input",
                "Неверные параметры запроса",
            ),
            _ => Self::new(
                StatusCode::INTERNAL_SERVER_ERROR,
                error.code(),
                "Не удалось выполнить операцию",
            ),
        }
    }
}

impl From<serde_json::Error> for HttpError {
    fn from(error: serde_json::Error) -> Self {
        HttpError::from(Error::Json(error))
    }
}

impl IntoResponse for HttpError {
    fn into_response(self) -> Response {
        let mut response = (
            self.status,
            Json(json!({"error": self.message, "code": self.code})),
        )
            .into_response();
        if let Some(seconds) = self.retry_after {
            response
                .headers_mut()
                .insert(axum::http::header::RETRY_AFTER, seconds.into());
        }
        response
    }
}
