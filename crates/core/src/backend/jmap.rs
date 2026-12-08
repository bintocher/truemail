//! JMAP Core + Mail transport (RFC 8620 / RFC 8621).

use super::{
    DiscoveredFolder, DiscoveredMessage, FolderSyncCursor, ImapDiscovery, MailBackend,
    OutgoingMessage,
};
use crate::model::FolderRole;
use crate::{Error, ErrorKind, Result};
use async_trait::async_trait;
use futures::{StreamExt, TryStreamExt, stream};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::collections::{HashMap, HashSet};
use std::time::Duration;
use url::Url;

const CORE: &str = "urn:ietf:params:jmap:core";
const MAIL: &str = "urn:ietf:params:jmap:mail";
const SUBMISSION: &str = "urn:ietf:params:jmap:submission";
const EMAIL_QUERY_PAGE_SIZE: usize = 500;

#[derive(Debug, Clone)]
pub struct JmapBackend {
    pub session_url: String,
    pub username: String,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
struct Session {
    capabilities: HashMap<String, Value>,
    #[serde(default)]
    accounts: HashMap<String, SessionAccount>,
    primary_accounts: HashMap<String, String>,
    api_url: String,
    download_url: String,
    upload_url: String,
    event_source_url: Option<String>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
struct SessionAccount {
    #[serde(default)]
    is_read_only: bool,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
struct Mailbox {
    id: String,
    name: String,
    parent_id: Option<String>,
    role: Option<String>,
    #[serde(default)]
    total_emails: i64,
    #[serde(default)]
    unread_emails: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct JmapCursor {
    query_state: String,
    email_state: String,
    #[serde(default)]
    retention_days: Option<i64>,
    #[serde(default)]
    archive_pending: bool,
}

#[derive(Debug)]
struct QueryResult {
    ids: Vec<String>,
    query_state: String,
    full: bool,
    removed: Vec<String>,
}

struct ProjectionPolicy<'a> {
    cursors: &'a HashMap<String, FolderSyncCursor>,
    body_ids: &'a HashSet<String>,
    cutoff: Option<i64>,
    max_body_bytes: u64,
}

fn mail_date(value: &Value, property: &str) -> Option<chrono::DateTime<chrono::Utc>> {
    crate::storage::repo::parse_utc_time(value[property].as_str()?)
}

fn metadata_projection(value: &Value) -> Vec<u8> {
    let mut raw = String::new();
    for header in [
        "From",
        "To",
        "Cc",
        "Bcc",
        "Reply-To",
        "Message-ID",
        "In-Reply-To",
        "References",
    ] {
        let field = format!("header:{header}:asRaw");
        if let Some(text) = value[&field].as_str() {
            raw.push_str(&format!(
                "{header}: {}\r\n",
                text.replace(['\r', '\n'], " ")
            ));
        }
    }
    if let Some(subject) = value["subject"].as_str() {
        raw.push_str(&format!(
            "Subject: {}\r\n",
            subject.replace(['\r', '\n'], " ")
        ));
    }
    if let Some(date) = mail_date(value, "sentAt").or_else(|| mail_date(value, "receivedAt")) {
        raw.push_str(&format!("Date: {}\r\n", date.to_rfc2822()));
    }
    raw.push_str("MIME-Version: 1.0\r\nContent-Type: text/plain; charset=utf-8\r\nX-Truemail-Body-Pending: true\r\n\r\n");
    raw.push_str(value["preview"].as_str().unwrap_or_default());
    raw.into_bytes()
}

fn backend_error(scope: &str, message: impl std::fmt::Display) -> Error {
    Error::Backend {
        backend: format!("jmap-{scope}"),
        message: message.to_string(),
    }
}

fn request_error(scope: &str, error: reqwest::Error) -> Error {
    Error::from_reqwest(format!("jmap-{scope}"), error)
}

fn http_error(scope: &str, status: reqwest::StatusCode, message: String) -> Error {
    let backend = format!("jmap-{scope}");
    // Код ответа известен здесь напрямую (G2, error-kinds-and-messages.md).
    let code = Some(status.as_u16());
    match status {
        reqwest::StatusCode::UNAUTHORIZED => Error::classified_backend_with_code(
            backend,
            ErrorKind::InvalidCredentials,
            message,
            code,
        ),
        reqwest::StatusCode::FORBIDDEN => {
            Error::classified_backend_with_code(backend, ErrorKind::Forbidden, message, code)
        }
        reqwest::StatusCode::REQUEST_TIMEOUT => {
            Error::classified_backend_with_code(backend, ErrorKind::Timeout, message, code)
        }
        reqwest::StatusCode::TOO_MANY_REQUESTS => Error::RateLimited {
            backend,
            retry_at: chrono::Utc::now() + chrono::Duration::minutes(1),
            message,
            response_code: code,
        },
        _ => Error::classified_backend_with_code(
            backend,
            ErrorKind::ServerUnavailable,
            message,
            code,
        ),
    }
}

fn client() -> Result<reqwest::Client> {
    reqwest::Client::builder()
        .connect_timeout(Duration::from_secs(10))
        .timeout(Duration::from_secs(90))
        .redirect(crate::service_url::redirects())
        .build()
        .map_err(|error| backend_error("client", error))
}

fn validate_session_url(value: &str) -> Result<Url> {
    crate::service_url::parse(value)
}

impl JmapBackend {
    async fn session(&self, password: &str) -> Result<Session> {
        let url = validate_session_url(&self.session_url)?;
        let response = client()?
            .get(url)
            .basic_auth(&self.username, Some(password))
            .send()
            .await
            .map_err(|error| request_error("session", error))?;
        let session: Session = response_json(response, "session").await?;
        for endpoint in [&session.api_url, &session.download_url, &session.upload_url]
            .into_iter()
            .chain(session.event_source_url.iter())
        {
            crate::service_url::parse(endpoint)?;
            crate::service_url::resolve(&self.session_url, endpoint)?;
        }
        Ok(session)
    }

    async fn api(&self, session: &Session, password: &str, calls: Vec<Value>) -> Result<Value> {
        let mut using = vec![CORE, MAIL];
        if session.capabilities.contains_key(SUBMISSION) {
            using.push(SUBMISSION);
        }
        let response = client()?
            .post(crate::service_url::resolve(
                &self.session_url,
                &session.api_url,
            )?)
            .basic_auth(&self.username, Some(password))
            .json(&json!({
                "using": using,
                "methodCalls": calls,
            }))
            .send()
            .await
            .map_err(|error| request_error("api", error))?;
        response_json(response, "api").await
    }

    fn mail_account<'a>(&self, session: &'a Session) -> Result<&'a str> {
        session
            .primary_accounts
            .get(MAIL)
            .map(String::as_str)
            .ok_or_else(|| backend_error("session", "сервер не объявил primary mail account"))
    }

    fn submission_account<'a>(&self, session: &'a Session) -> Result<&'a str> {
        session
            .primary_accounts
            .get(SUBMISSION)
            .or_else(|| session.primary_accounts.get(MAIL))
            .map(String::as_str)
            .ok_or_else(|| backend_error("submission", "нет primary submission account"))
    }

    async fn mailboxes(&self, session: &Session, password: &str) -> Result<Vec<Mailbox>> {
        let account_id = self.mail_account(session)?;
        let response = self
            .api(
                session,
                password,
                vec![json!(["Mailbox/get", {
                    "accountId": account_id,
                    "properties": ["id", "name", "parentId", "role", "totalEmails", "unreadEmails"]
                }, "mailboxes"])],
            )
            .await?;
        serde_json::from_value(method_args(&response, "mailboxes")?["list"].clone())
            .map_err(|error| backend_error("mailboxes", error))
    }

    async fn query_mailbox(
        &self,
        session: &Session,
        password: &str,
        account_id: &str,
        mailbox_id: &str,
        cursor: Option<&JmapCursor>,
        (after, before): (Option<&str>, Option<&str>),
    ) -> Result<QueryResult> {
        let mut filter = json!({"inMailbox": mailbox_id});
        if let Some(after) = after {
            filter["after"] = json!(after);
        }
        if let Some(before) = before {
            filter["before"] = json!(before);
        }
        if let Some(cursor) = cursor {
            let response = self
                .api(
                    session,
                    password,
                    vec![json!(["Email/queryChanges", {
                        "accountId": account_id,
                        "filter": filter,
                        "sort": [{"property": "receivedAt", "isAscending": false}],
                        "sinceQueryState": cursor.query_state,
                        "maxChanges": EMAIL_QUERY_PAGE_SIZE
                    }, "query"])],
                )
                .await?;
            if let Ok(args) = method_args(&response, "query") {
                let ids = args["added"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter_map(|item| item["id"].as_str().map(str::to_owned))
                    .collect();
                let removed = string_array(&args["removed"]);
                return Ok(QueryResult {
                    ids,
                    query_state: required_string(args, "newQueryState")?,
                    full: false,
                    removed,
                });
            }
        }

        let mut ids = Vec::new();
        let mut seen_ids = HashSet::new();
        let mut expected_state = None;
        let mut total = None;
        loop {
            let response = self
                .api(
                    session,
                    password,
                    vec![json!(["Email/query", {
                        "accountId": account_id,
                        "filter": filter,
                        "sort": [{"property": "receivedAt", "isAscending": false}],
                        "position": ids.len(),
                        "limit": EMAIL_QUERY_PAGE_SIZE,
                        "calculateTotal": true
                    }, "query"])],
                )
                .await?;
            let args = method_args(&response, "query")?;
            let state = required_string(args, "queryState")?;
            if args["position"].as_u64() != Some(ids.len() as u64)
                || expected_state
                    .as_ref()
                    .is_some_and(|expected| expected != &state)
            {
                return Err(backend_error(
                    "query",
                    "результат поиска изменился между страницами",
                ));
            }
            expected_state = Some(state.clone());
            if let Some(value) = args["total"].as_u64() {
                if total.is_some_and(|expected| value != expected) {
                    return Err(backend_error(
                        "query",
                        "число писем изменилось между страницами",
                    ));
                }
                total = Some(value);
            }
            let page = required_ids(args, "ids")?;
            let empty = page.is_empty();
            for id in page {
                if !seen_ids.insert(id.clone()) {
                    return Err(backend_error(
                        "query",
                        "письмо повторяется на страницах поиска",
                    ));
                }
                ids.push(id);
            }
            if total.is_some_and(|value| {
                (ids.len() as u64) > value || (empty && (ids.len() as u64) < value)
            }) {
                return Err(backend_error("query", "поиск вернул неполный список писем"));
            }
            let full = total == Some(ids.len() as u64);
            if full || empty {
                return Ok(QueryResult {
                    full,
                    ids,
                    query_state: state,
                    removed: Vec::new(),
                });
            }
        }
    }

    async fn email_changes(
        &self,
        session: &Session,
        password: &str,
        account_id: &str,
        since_state: Option<&str>,
    ) -> Result<(HashSet<String>, Option<String>)> {
        let Some(since_state) = since_state else {
            return Ok((HashSet::new(), None));
        };
        let mut state = since_state.to_owned();
        let mut seen_states = HashSet::from([state.clone()]);
        let mut ids = HashSet::new();
        loop {
            let response = self
                .api(
                    session,
                    password,
                    vec![json!(["Email/changes", {
                        "accountId": account_id,
                        "sinceState": state,
                        "maxChanges": 2000
                    }, "changes"])],
                )
                .await?;
            let Ok(args) = method_args(&response, "changes") else {
                return Ok((HashSet::new(), None));
            };
            for key in ["created", "updated", "destroyed"] {
                ids.extend(required_ids(args, key)?);
            }
            if required_string(args, "oldState")? != state {
                return Err(backend_error(
                    "changes",
                    "ответ не соответствует запрошенному состоянию",
                ));
            }
            state = required_string(args, "newState")?;
            match args["hasMoreChanges"].as_bool() {
                Some(false) => return Ok((ids, Some(state))),
                Some(true) if seen_states.insert(state.clone()) => {}
                _ => {
                    return Err(backend_error(
                        "changes",
                        "сервер не продвинул состояние изменений",
                    ));
                }
            }
        }
    }

    async fn get_emails(
        &self,
        session: &Session,
        password: &str,
        account_id: &str,
        ids: &[String],
    ) -> Result<(Vec<Value>, String, HashSet<String>)> {
        if ids.is_empty() {
            let response = self
                .api(
                    session,
                    password,
                    vec![json!(["Email/get", {
                        "accountId": account_id,
                        "ids": [],
                        "properties": ["id"]
                    }, "emails"])],
                )
                .await?;
            let args = method_args(&response, "emails")?;
            return Ok((Vec::new(), required_string(args, "state")?, HashSet::new()));
        }
        let mut values = Vec::new();
        let mut not_found = HashSet::new();
        let mut state = None;
        for chunk in ids.chunks(50) {
            let response = self
                .api(
                    session,
                    password,
                    vec![json!(["Email/get", {
                        "accountId": account_id,
                        "ids": chunk,
                        "properties": ["id", "blobId", "mailboxIds", "keywords", "size", "receivedAt", "sentAt",
                            "subject", "preview", "hasAttachment", "header:From:asRaw", "header:To:asRaw",
                            "header:Cc:asRaw", "header:Bcc:asRaw", "header:Reply-To:asRaw",
                            "header:Message-ID:asRaw", "header:In-Reply-To:asRaw", "header:References:asRaw"]
                    }, "emails"])],
                )
                .await?;
            let args = method_args(&response, "emails")?;
            state = Some(required_string(args, "state")?);
            let list = args["list"]
                .as_array()
                .ok_or_else(|| backend_error("emails", "Email/get не вернул список"))?;
            let expected: HashSet<_> = chunk.iter().map(String::as_str).collect();
            let mut accounted_for = HashSet::new();
            for value in list {
                let id = required_string(value, "id")?;
                if !expected.contains(id.as_str()) || !accounted_for.insert(id) {
                    return Err(backend_error(
                        "emails",
                        "Email/get вернул лишний или повторный ID",
                    ));
                }
                values.push(value.clone());
            }
            if !args["notFound"].is_null() {
                for id in required_ids(args, "notFound")? {
                    if !expected.contains(id.as_str()) || !accounted_for.insert(id.clone()) {
                        return Err(backend_error(
                            "emails",
                            "Email/get вернул неверный notFound",
                        ));
                    }
                    not_found.insert(id);
                }
            }
        }
        Ok((
            values,
            state.ok_or_else(|| backend_error("emails", "Email/get не вернул state"))?,
            not_found,
        ))
    }

    async fn download_raw(
        &self,
        session: &Session,
        password: &str,
        account_id: &str,
        blob_id: &str,
    ) -> Result<Vec<u8>> {
        let url = expand_download_url(&session.download_url, account_id, blob_id);
        let url = crate::service_url::resolve(&self.session_url, &url)?;
        let response = client()?
            .get(url)
            .basic_auth(&self.username, Some(password))
            .header(reqwest::header::ACCEPT, "message/rfc822")
            .send()
            .await
            .map_err(|error| request_error("download", error))?;
        response_bytes(response, "download").await
    }

    async fn discover_messages(
        &self,
        session: &Session,
        password: &str,
        account_id: &str,
        ids: &[String],
        mailbox: Option<&str>,
        policy: Option<&ProjectionPolicy<'_>>,
    ) -> Result<(Vec<DiscoveredMessage>, HashSet<String>)> {
        if ids.is_empty() {
            return Ok((Vec::new(), HashSet::new()));
        }
        let (values, _, not_found) = self.get_emails(session, password, account_id, ids).await?;
        if values.iter().any(|message| {
            !message["mailboxIds"].as_object().is_some_and(|mailboxes| {
                !mailboxes.is_empty()
                    && mailboxes
                        .values()
                        .all(|member| member.as_bool() == Some(true))
            })
        }) {
            return Err(backend_error(
                "emails",
                "Email/get вернул неверный список папок письма",
            ));
        }
        if policy.is_none() && values.len() + not_found.len() != ids.len() {
            return Err(backend_error(
                "archive",
                "Email/get не вернул часть запрошенных писем",
            ));
        }
        let downloads = stream::iter(values.into_iter().map(|value| async move {
            let id = required_string(&value, "id")?;
            let received_at = mail_date(&value, "receivedAt").map(|date| date.timestamp_millis());
            let fetch_body = policy.is_none_or(|policy| {
                policy.body_ids.contains(&id)
                    && received_at
                        .is_none_or(|date| policy.cutoff.is_none_or(|cutoff| date >= cutoff))
                    && value["size"]
                        .as_u64()
                        .is_none_or(|size| size <= policy.max_body_bytes)
                    && value["mailboxIds"].as_object().into_iter().flatten().any(
                        |(folder, enabled)| {
                            enabled.as_bool() == Some(true)
                                && !policy
                                    .cursors
                                    .get(folder)
                                    .or_else(|| policy.cursors.get(super::UNLISTED_FOLDER_CURSOR))
                                    .is_some_and(|cursor| cursor.metadata_only)
                        },
                    )
            });
            let raw = if fetch_body {
                let blob_id = required_string(&value, "blobId")?;
                self.download_raw(session, password, account_id, &blob_id)
                    .await?
            } else {
                metadata_projection(&value)
            };
            Ok::<_, Error>((value, id, raw, fetch_body, received_at))
        }))
        .buffer_unordered(8)
        .try_collect::<Vec<_>>()
        .await?;
        let mut messages = Vec::new();
        for (value, id, raw, fetched, received_at) in downloads {
            let keywords = value["keywords"].as_object();
            for (mailbox_id, enabled) in value["mailboxIds"].as_object().into_iter().flatten() {
                if enabled.as_bool() != Some(true) || mailbox.is_some_and(|id| id != mailbox_id) {
                    continue;
                }
                messages.push(DiscoveredMessage {
                    received_at_ms: received_at,
                    uidvalidity: None,
                    folder_path: mailbox_id.to_owned(),
                    uid: stable_uid(&id),
                    remote_id: Some(id.clone()),
                    size: value["size"]
                        .as_u64()
                        .and_then(|size| u32::try_from(size).ok()),
                    seen: keyword(keywords, "$seen"),
                    flagged: keyword(keywords, "$flagged"),
                    answered: keyword(keywords, "$answered"),
                    draft: keyword(keywords, "$draft"),
                    raw: raw.clone(),
                    body_fetched: fetched,
                    has_attachments: value["hasAttachment"].as_bool(),
                });
            }
        }
        Ok((messages, not_found))
    }

    async fn discover_scope(
        &self,
        password: &str,
        cursors: &HashMap<String, FolderSyncCursor>,
        inbox_only: bool,
        retention_days: Option<i64>,
    ) -> Result<ImapDiscovery> {
        let optional_deadline = tokio::time::Instant::now() + Duration::from_secs(75);
        let session = self.session(password).await?;
        let account_id = self.mail_account(&session)?.to_owned();
        let mailboxes = self.mailboxes(&session, password).await?;
        let requested = cursors
            .iter()
            .find_map(|(id, cursor)| cursor.refresh_selected.then_some(id.as_str()));
        let mut selected: Vec<_> = mailboxes
            .iter()
            .filter(|mailbox| {
                requested.is_none_or(|id| mailbox.id == id)
                    && (!inbox_only || mailbox.role.as_deref() == Some("inbox"))
            })
            .collect();
        selected.sort_by_key(|mailbox| mailbox.role.as_deref() != Some("inbox"));
        if selected.is_empty() && requested.is_none() {
            return Err(backend_error("mailboxes", "папка Входящие не найдена"));
        }

        let parsed_cursors: HashMap<_, _> = cursors
            .iter()
            .filter_map(|(id, cursor)| {
                serde_json::from_str::<JmapCursor>(cursor.sync_token.as_deref()?)
                    .ok()
                    .map(|parsed| (id.as_str(), parsed))
            })
            .collect();
        let default = cursors.get(super::UNLISTED_FOLDER_CURSOR);
        let retention_days = retention_days
            .or_else(|| default.and_then(|cursor| cursor.retention_days))
            .or_else(|| {
                parsed_cursors
                    .values()
                    .find_map(|cursor| cursor.retention_days)
            })
            .unwrap_or_default();
        let cutoff = if retention_days > 0 {
            chrono::TimeDelta::try_days(retention_days)
                .and_then(|duration| chrono::Utc::now().checked_sub_signed(duration))
        } else {
            None
        };
        let after = cutoff.map(|date| date.to_rfc3339_opts(chrono::SecondsFormat::Secs, true));
        let max_body_bytes = default
            .and_then(|cursor| cursor.cache_body_bytes)
            .unwrap_or_else(|| {
                (crate::model::LimitSet::defaults().get(crate::model::LIMIT_BODY_PREFETCH_SIZE_MB)
                    as u64)
                    * 1024
                    * 1024
            });
        let mut states = selected.iter().map(|mailbox| {
            parsed_cursors
                .get(mailbox.id.as_str())
                .map(|cursor| cursor.email_state.as_str())
        });
        let previous_email_state = states
            .next()
            .flatten()
            .filter(|state| states.all(|next| next == Some(*state)));
        let (mut changed_ids, changed_state) = if requested.is_some() {
            (HashSet::new(), previous_email_state.map(str::to_owned))
        } else {
            self.email_changes(&session, password, &account_id, previous_email_state)
                .await?
        };
        let had_email_changes = changed_state.is_some();
        // Запоминаем состояние до чтения папок: изменения, пришедшие во время
        // поиска или загрузки, попадут в следующий проход.
        let email_state = match changed_state {
            Some(state) => state,
            None => {
                self.get_emails(&session, password, &account_id, &[])
                    .await?
                    .1
            }
        };

        let local_ids: HashMap<_, HashSet<&str>> = cursors
            .iter()
            .map(|(path, cursor)| {
                (
                    path.as_str(),
                    cursor.known_remote_ids.iter().map(String::as_str).collect(),
                )
            })
            .collect();
        let locally_known: HashSet<_> = local_ids
            .values()
            .flat_map(|ids| ids.iter().copied())
            .collect();
        let mut query_results = HashMap::new();
        let mut all_full = !inbox_only && requested.is_none();
        let mut snapshot = HashSet::new();
        let mut server_remote_ids = Vec::new();
        let mut body_ids = HashSet::new();
        let mut archive_pending = HashSet::new();
        let bounded = inbox_only || default.is_some_and(|cursor| cursor.bounded_pass);
        let mut flags_deferred = false;
        for mailbox in &selected {
            let result = self
                .query_mailbox(
                    &session,
                    password,
                    &account_id,
                    &mailbox.id,
                    parsed_cursors
                        .get(mailbox.id.as_str())
                        .filter(|_| had_email_changes && requested.is_none()),
                    (None, None),
                )
                .await?;
            let previous = parsed_cursors.get(mailbox.id.as_str());
            let policy_changed =
                previous.is_none_or(|cursor| cursor.retention_days != Some(retention_days));
            let had_pending_archive = previous.is_some_and(|cursor| cursor.archive_pending);
            let rebuild_archive =
                result.full || !inbox_only && (policy_changed || had_pending_archive);
            let archive = if requested.is_none() && rebuild_archive {
                if after.is_some() || !result.full {
                    Some(
                        self.query_mailbox(
                            &session,
                            password,
                            &account_id,
                            &mailbox.id,
                            None,
                            (after.as_deref(), None),
                        )
                        .await?
                        .ids,
                    )
                } else {
                    Some(result.ids.clone())
                }
            } else {
                None
            };
            let imported = if let Some(archive) = &archive {
                let known = local_ids.get(mailbox.id.as_str());
                let mut missing = archive
                    .iter()
                    .filter(|id| !known.is_some_and(|known| known.contains(id.as_str())));
                let imported = missing
                    .by_ref()
                    .take(EMAIL_QUERY_PAGE_SIZE)
                    .collect::<Vec<_>>();
                if missing.next().is_some() {
                    archive_pending.insert(mailbox.id.clone());
                }
                if result.full
                    && let Some(known) = known
                {
                    // Дата ограничивает поиск новых писем, но известные
                    // письма видны и за пределами окна. Ограниченный проход
                    // сохраняет курсор, пока не проверены все их флаги.
                    let cap = if bounded {
                        result.ids.len().min(EMAIL_QUERY_PAGE_SIZE)
                    } else {
                        result.ids.len()
                    };
                    let (current, deferred) = result.ids.split_at(cap);
                    changed_ids.extend(
                        current
                            .iter()
                            .filter(|id| known.contains(id.as_str()))
                            .cloned(),
                    );
                    flags_deferred |= deferred.iter().any(|id| known.contains(id.as_str()));
                }
                imported
            } else {
                if had_pending_archive {
                    archive_pending.insert(mailbox.id.clone());
                }
                let cap = if requested.is_some() {
                    EMAIL_QUERY_PAGE_SIZE
                } else {
                    result.ids.len()
                };
                result.ids.iter().take(cap).collect()
            };
            changed_ids.extend(imported.iter().map(|id| (*id).clone()));
            if !cursors
                .get(&mailbox.id)
                .or_else(|| cursors.get(super::UNLISTED_FOLDER_CURSOR))
                .is_some_and(|cursor| cursor.metadata_only)
            {
                for id in imported {
                    if body_ids.len() >= 16 {
                        break;
                    }
                    body_ids.insert(id.clone());
                }
            }
            changed_ids.extend(result.removed.iter().cloned());
            if result.full {
                snapshot.extend(result.ids.iter().cloned());
                server_remote_ids.push((mailbox.id.clone(), result.ids.clone()));
            } else {
                all_full = false;
            }
            query_results.insert(mailbox.id.clone(), result);
        }
        let active_paths: HashSet<_> = mailboxes.iter().map(|folder| folder.id.as_str()).collect();
        if requested.is_none() {
            for (path, ids) in &server_remote_ids {
                let known = local_ids.get(path.as_str());
                changed_ids.extend(
                    ids.iter()
                        .filter(|id| {
                            locally_known.contains(id.as_str())
                                && !known.is_some_and(|known| known.contains(id.as_str()))
                        })
                        .cloned(),
                );
                if let Some(known) = known {
                    // Две папки могли читаться в разные моменты переноса.
                    // Отсутствие известного ID даже во всём объединении
                    // снимков перепроверяем отдельным Email/get.
                    let listed: HashSet<_> = ids.iter().map(String::as_str).collect();
                    changed_ids.extend(known.difference(&listed).map(|id| (*id).to_owned()));
                }
            }
            // Mailbox/get может убрать папку до того, как дельта выдаст
            // назначение для уже известных писем.
            for (path, ids) in &local_ids {
                if !active_paths.contains(path) {
                    changed_ids.extend(ids.iter().map(|id| (*id).to_owned()));
                }
            }
        }
        let mut fetch_ids: Vec<_> = changed_ids.iter().cloned().collect();
        fetch_ids.sort_unstable();
        let (mut messages, mut not_found) = self
            .discover_messages(
                &session,
                password,
                &account_id,
                &fetch_ids,
                None,
                Some(&ProjectionPolicy {
                    cursors,
                    body_ids: &body_ids,
                    cutoff: cutoff.map(|date| date.timestamp_millis()),
                    max_body_bytes,
                }),
            )
            .await?;

        if let Some(requested) = requested {
            // Отдельно проверяем изменения за первой страницей и судьбу писем,
            // ушедших из выбранной папки. Неполный ответ не подтверждает их удаление.
            let listed: HashSet<_> = query_results
                .get(requested)
                .into_iter()
                .flat_map(|result| result.ids.iter().map(String::as_str))
                .collect();
            let removed: HashSet<_> = cursors
                .get(requested)
                .into_iter()
                .flat_map(|cursor| &cursor.known_remote_ids)
                .filter(|id| !listed.contains(id.as_str()))
                .cloned()
                .collect();
            let mut additional = removed.clone();
            if let Some(since) = previous_email_state
                && tokio::time::Instant::now() < optional_deadline
            {
                let deadline =
                    optional_deadline.min(tokio::time::Instant::now() + Duration::from_secs(3));
                if let Ok(Ok((mut delta, Some(_)))) = tokio::time::timeout_at(
                    deadline,
                    self.email_changes(&session, password, &account_id, Some(since)),
                )
                .await
                {
                    delta.retain(|id| listed.contains(id.as_str()) && !changed_ids.contains(id));
                    additional.extend(delta);
                }
            }
            let mut ids: Vec<_> = additional.difference(&changed_ids).cloned().collect();
            ids.sort_unstable();
            // Если дополнительный запрос завершился не полностью или не
            // уложился в отведённое время, его ID не подтверждают удаление.
            changed_ids.extend(ids.iter().cloned());
            if !ids.is_empty() && tokio::time::Instant::now() < optional_deadline {
                let policy = ProjectionPolicy {
                    cursors,
                    body_ids: &HashSet::new(),
                    cutoff: cutoff.map(|date| date.timestamp_millis()),
                    max_body_bytes,
                };
                if let Ok(Ok((extra, missing))) = tokio::time::timeout_at(
                    optional_deadline,
                    self.discover_messages(
                        &session,
                        password,
                        &account_id,
                        &ids,
                        None,
                        Some(&policy),
                    ),
                )
                .await
                {
                    not_found.extend(missing);
                    messages.extend(extra);
                }
            }
        }
        // Запись в папку, которой ещё нет в Mailbox/get, нельзя сохранить.
        // Сохраняем старое письмо и курсор до следующей сверки структуры.
        messages.retain(|message| active_paths.contains(message.folder_path.as_str()));
        let observed_ids: HashSet<_> = messages
            .iter()
            .filter_map(|message| message.remote_id.as_deref())
            .collect();
        not_found.retain(|id| !observed_ids.contains(id.as_str()));
        let unresolved: HashSet<_> = changed_ids
            .iter()
            .filter(|id| !observed_ids.contains(id.as_str()) && !not_found.contains(*id))
            .cloned()
            .collect();
        changed_ids.retain(|id| !unresolved.contains(id));
        snapshot.extend(
            unresolved
                .iter()
                .filter(|id| locally_known.contains(id.as_str()))
                .cloned(),
        );
        let mut retain_folder_paths = HashSet::new();
        for (path, ids) in &local_ids {
            if !active_paths.contains(path) && ids.iter().any(|id| unresolved.contains(*id)) {
                retain_folder_paths.insert((*path).to_owned());
            }
        }
        let mut fresh_by_folder: HashMap<&str, Vec<&str>> = HashMap::new();
        for message in &messages {
            if let Some(id) = message.remote_id.as_deref() {
                fresh_by_folder
                    .entry(message.folder_path.as_str())
                    .or_default()
                    .push(id);
                snapshot.insert(id.to_owned());
            }
        }
        snapshot.retain(|id| !not_found.contains(id));
        for (path, ids) in &mut server_remote_ids {
            ids.retain(|id| !not_found.contains(id));
            let carried = local_ids
                .get(path.as_str())
                .into_iter()
                .flatten()
                .filter(|id| unresolved.contains(**id))
                .copied();
            let fresh = fresh_by_folder
                .get(path.as_str())
                .into_iter()
                .flatten()
                .copied();
            // Email/get был позже снимка. Не снимаем подтверждённую им
            // проекцию и оставляем прежнюю строку при неполном ответе.
            let mut seen: HashSet<_> = ids.iter().map(String::as_str).collect();
            let extra = carried
                .chain(fresh)
                .filter(|id| seen.insert(*id))
                .map(str::to_owned)
                .collect::<Vec<_>>();
            ids.extend(extra);
        }

        let folders = mailboxes
            .into_iter()
            .map(|mailbox| {
                let sync_token = query_results
                    .get(mailbox.id.as_str())
                    .filter(|_| unresolved.is_empty() && !flags_deferred)
                    .map(|result| {
                        serde_json::to_string(&JmapCursor {
                            query_state: result.query_state.clone(),
                            email_state: email_state.clone(),
                            archive_pending: archive_pending.contains(&mailbox.id),
                            retention_days: if requested.is_some() {
                                parsed_cursors
                                    .get(mailbox.id.as_str())
                                    .and_then(|cursor| cursor.retention_days)
                            } else {
                                Some(retention_days)
                            },
                        })
                        .expect("JMAP cursor JSON")
                    });
                DiscoveredFolder {
                    remote_path: mailbox.id,
                    display_name: mailbox.name,
                    role: mailbox.role.as_deref().and_then(jmap_role),
                    role_inferred: false,
                    counts_known: true,
                    parent_remote_path: mailbox.parent_id,
                    unread_count: mailbox.unread_emails,
                    total_count: mailbox.total_emails,
                    uidvalidity: None,
                    uidnext: None,
                    highestmodseq: None,
                    sync_token,
                }
            })
            .collect();

        Ok(ImapDiscovery {
            folders,
            messages,
            server_remote_ids,
            server_uids: Vec::new(),
            reset_folders: Vec::new(),
            remote_snapshot: all_full.then(|| snapshot.into_iter().collect()),
            changed_remote_ids: changed_ids.into_iter().collect(),
            flag_updates: Vec::new(),
            deleted_uids: Vec::new(),
            skipped_folders: Vec::new(),
            retain_folder_paths: retain_folder_paths.into_iter().collect(),
        })
    }

    async fn email_set(&self, password: &str, update: Value, destroy: Vec<String>) -> Result<()> {
        let session = self.session(password).await?;
        let account_id = self.mail_account(&session)?;
        let response = self
            .api(
                &session,
                password,
                vec![json!(["Email/set", {
                    "accountId": account_id,
                    "update": update,
                    "destroy": destroy
                }, "set"])],
            )
            .await?;
        let args = named_method_args(&response, "set", "Email/set")?;
        if destroy.is_empty() {
            ensure_set_succeeded(args, "Email/set")?;
            return confirm_updated(args, &update);
        }
        let destroyed = string_array(&args["destroyed"]);
        for id in destroy {
            let failure = &args["notDestroyed"][&id];
            if !destroyed.contains(&id) && failure["type"].as_str() != Some("notFound") {
                return Err(backend_error(
                    "set",
                    format!("сервер не подтвердил безвозвратное удаление: {failure}"),
                ));
            }
        }
        Ok(())
    }

    async fn send_message(
        &self,
        password: &str,
        message: OutgoingMessage,
    ) -> std::result::Result<(), super::SendFailure> {
        let session = self.session(password).await?;
        if !session.capabilities.contains_key(SUBMISSION) {
            return Err(backend_error(
                "submission",
                "сервер не объявил JMAP Submission capability",
            )
            .into());
        }
        let account_id = self.mail_account(&session)?.to_owned();
        let submission_account_id = self.submission_account(&session)?.to_owned();
        let raw = super::smtp::build_message_with_bcc(message)?.formatted();
        let upload_url = expand_upload_url(&session.upload_url, &account_id);
        let upload_url = crate::service_url::resolve(&self.session_url, &upload_url)?;
        let upload = client()?
            .post(upload_url)
            .basic_auth(&self.username, Some(password))
            .header(reqwest::header::CONTENT_TYPE, "message/rfc822")
            .body(raw)
            .send()
            .await
            .map_err(|error| request_error("upload", error))?;
        let upload: Value = response_json(upload, "upload").await?;
        let blob_id = required_string(&upload, "blobId")?;
        let mailboxes = self.mailboxes(&session, password).await?;
        let drafts = mailboxes
            .iter()
            .find(|mailbox| mailbox.role.as_deref() == Some("drafts"))
            .or_else(|| mailboxes.first())
            .ok_or_else(|| backend_error("submission", "нет доступного mailbox для import"))?;
        let sent = mailboxes
            .iter()
            .find(|mailbox| mailbox.role.as_deref() == Some("sent"));

        let import = self
            .api(
                &session,
                password,
                vec![json!(["Email/import", {
                    "accountId": account_id,
                    "emails": {"draft": {
                        "blobId": blob_id,
                        "mailboxIds": {drafts.id.clone(): true},
                        "keywords": {"$draft": true}
                    }}
                }, "import"])],
            )
            .await?;
        let imported = named_method_args(&import, "import", "Email/import")?;
        ensure_set_succeeded(imported, "Email/import")?;
        let email_id = required_string(&imported["created"]["draft"], "id")?;

        let identities = self
            .api(
                &session,
                password,
                vec![json!(["Identity/get", {"accountId": submission_account_id}, "identities"])],
            )
            .await?;
        let identity_id = method_args(&identities, "identities")?["list"]
            .as_array()
            .and_then(|list| list.first())
            .and_then(|identity| identity["id"].as_str())
            .ok_or_else(|| backend_error("submission", "Identity/get не вернул identity"))?;
        let mut success_patch = serde_json::Map::new();
        success_patch.insert(
            format!("mailboxIds/{}", patch_segment(&drafts.id)),
            Value::Null,
        );
        success_patch.insert("keywords/$draft".into(), Value::Null);
        if let Some(sent) = sent {
            success_patch.insert(
                format!("mailboxIds/{}", patch_segment(&sent.id)),
                Value::Bool(true),
            );
        }
        let submission = self
            .api(
                &session,
                password,
                vec![json!(["EmailSubmission/set", {
                    "accountId": submission_account_id,
                    "create": {"send": {"emailId": email_id, "identityId": identity_id}},
                    "onSuccessUpdateEmail": {"#send": Value::Object(success_patch)}
                }, "submission"])],
            )
            .await
            .map_err(super::request_failure)?;
        confirm_submission(&submission)
    }
}

#[async_trait]
impl MailBackend for JmapBackend {
    async fn check_permanent_delete(&self, _email: &str, credential: &str) -> Result<()> {
        let session = self.session(credential).await?;
        let account = self.mail_account(&session)?;
        if session
            .accounts
            .get(account)
            .is_some_and(|account| account.is_read_only)
        {
            return Err(Error::PermanentDeleteUnavailable);
        }
        Ok(())
    }

    fn provider_id(&self) -> &'static str {
        "jmap"
    }

    async fn validate(&self, _email: &str, credential: &str) -> Result<()> {
        let session = self.session(credential).await?;
        if !session.capabilities.contains_key(MAIL) {
            return Err(backend_error(
                "session",
                "сервер не объявил JMAP Mail capability",
            ));
        }
        self.mail_account(&session).map(|_| ())
    }

    async fn discover(
        &self,
        _email: &str,
        credential: &str,
        cursors: &HashMap<String, FolderSyncCursor>,
        retention_days: i64,
    ) -> Result<ImapDiscovery> {
        self.discover_scope(credential, cursors, false, Some(retention_days))
            .await
    }

    async fn discover_folders(
        &self,
        _email: &str,
        credential: &str,
    ) -> Result<Vec<DiscoveredFolder>> {
        let session = self.session(credential).await?;
        Ok(self
            .mailboxes(&session, credential)
            .await?
            .into_iter()
            .map(|mailbox| DiscoveredFolder {
                remote_path: mailbox.id,
                display_name: mailbox.name,
                role: mailbox.role.as_deref().and_then(jmap_role),
                role_inferred: false,
                counts_known: true,
                parent_remote_path: mailbox.parent_id,
                unread_count: mailbox.unread_emails,
                total_count: mailbox.total_emails,
                uidvalidity: None,
                uidnext: None,
                highestmodseq: None,
                sync_token: None,
            })
            .collect())
    }

    async fn discover_inbox(
        &self,
        _email: &str,
        credential: &str,
        cursors: &HashMap<String, FolderSyncCursor>,
    ) -> Result<ImapDiscovery> {
        self.discover_scope(credential, cursors, true, None).await
    }

    async fn apply_operation(
        &self,
        _email: &str,
        credential: &str,
        operation: &str,
        payload: &str,
    ) -> Result<()> {
        let payload: Value = serde_json::from_str(payload)?;
        let id = payload["remote_id"]
            .as_str()
            .ok_or_else(|| Error::AccountConfig("JMAP outbox: нет remote_id".into()))?;
        let mut patch = serde_json::Map::new();
        match operation {
            "flag" => {
                let changes = super::FlagChanges::from_payload(&payload);
                if let Some(seen) = changes.seen {
                    patch.insert("keywords/$seen".into(), Value::Bool(seen));
                }
                if let Some(flagged) = changes.flagged {
                    patch.insert("keywords/$flagged".into(), Value::Bool(flagged));
                }
            }
            "move" => {
                let source = payload["folder_path"]
                    .as_str()
                    .ok_or_else(|| Error::AccountConfig("JMAP outbox: нет folder_path".into()))?;
                let target = payload["target_folder_path"].as_str().ok_or_else(|| {
                    Error::AccountConfig("JMAP outbox: нет target_folder_path".into())
                })?;
                patch.insert(format!("mailboxIds/{}", patch_segment(source)), Value::Null);
                patch.insert(
                    format!("mailboxIds/{}", patch_segment(target)),
                    Value::Bool(true),
                );
            }
            "delete" => {
                return self
                    .email_set(credential, json!({}), vec![id.to_owned()])
                    .await;
            }
            other => {
                return Err(Error::AccountConfig(format!(
                    "JMAP outbox: неизвестная операция {other}"
                )));
            }
        }
        if patch.is_empty() {
            return Ok(());
        }
        self.email_set(credential, json!({id: Value::Object(patch)}), Vec::new())
            .await
    }

    async fn create_folder(
        &self,
        _email: &str,
        credential: &str,
        parent_path: Option<&str>,
        name: &str,
    ) -> Result<String> {
        let session = self.session(credential).await?;
        let account_id = self.mail_account(&session)?;
        // "new-folder" - произвольный creation id из запроса: сервер вернёт
        // под этим же ключом реальный id новой Mailbox в "created".
        let response = self
            .api(
                &session,
                credential,
                vec![json!(["Mailbox/set", {
                    "accountId": account_id,
                    "create": {"new-folder": {"name": name.trim(), "parentId": parent_path}}
                }, "set"])],
            )
            .await?;
        let args = named_method_args(&response, "set", "Mailbox/set")?;
        ensure_set_succeeded(args, "Mailbox/set")?;
        required_string(&args["created"]["new-folder"], "id")
    }

    async fn rename_folder(
        &self,
        _email: &str,
        credential: &str,
        remote_path: &str,
        new_name: &str,
    ) -> Result<String> {
        let session = self.session(credential).await?;
        let account_id = self.mail_account(&session)?;
        let update = json!({remote_path: {"name": new_name}});
        let response = self
            .api(
                &session,
                credential,
                vec![json!(["Mailbox/set", {
                    "accountId": account_id,
                    "update": update
                }, "set"])],
            )
            .await?;
        let args = named_method_args(&response, "set", "Mailbox/set")?;
        ensure_set_succeeded(args, "Mailbox/set")?;
        confirm_updated(args, &update)?;
        Ok(remote_path.to_owned())
    }

    async fn delete_folder(&self, _email: &str, credential: &str, remote_path: &str) -> Result<()> {
        let session = self.session(credential).await?;
        let account_id = self.mail_account(&session)?;
        let response = self
            .api(
                &session,
                credential,
                vec![json!(["Mailbox/set", {
                    "accountId": account_id,
                    "destroy": [remote_path]
                }, "set"])],
            )
            .await?;
        let args = named_method_args(&response, "set", "Mailbox/set")?;
        ensure_set_succeeded(args, "Mailbox/set")?;
        if !string_array(&args["destroyed"])
            .iter()
            .any(|id| id == remote_path)
        {
            return Err(backend_error(
                "Mailbox/set",
                "сервер не подтвердил удаление папки",
            ));
        }
        Ok(())
    }

    async fn wait_for_change(&self, _email: &str, credential: &str) -> Result<()> {
        let session = self.session(credential).await?;
        let Some(template) = session.event_source_url else {
            tokio::time::sleep(Duration::from_secs(30)).await;
            return Ok(());
        };
        let url = template
            .replace("{types}", "Email,Mailbox")
            .replace("{closeafter}", "state")
            .replace("{ping}", "30");
        let url = crate::service_url::resolve(&self.session_url, &url)?;
        let response = client()?
            .get(url)
            .basic_auth(&self.username, Some(credential))
            .header(reqwest::header::ACCEPT, "text/event-stream")
            .send()
            .await
            .map_err(|error| request_error("events", error))?;
        let _ = response_bytes(response, "events").await?;
        Ok(())
    }

    async fn send(&self, message: OutgoingMessage, credential: &str) -> super::SendResult {
        self.send_message(credential, message).await?;
        Ok(super::SendOutcome::SavedOnServer)
    }

    async fn fetch_message_raw(
        &self,
        _email: &str,
        credential: &str,
        _folder_path: &str,
        _uid: super::ImapUid<'_>,
        remote_id: Option<&str>,
    ) -> Result<Vec<u8>> {
        let id = remote_id.ok_or_else(|| Error::AccountConfig("JMAP: нет remote_id".into()))?;
        let session = self.session(credential).await?;
        let account_id = self.mail_account(&session)?.to_owned();
        let (values, _, _) = self
            .get_emails(&session, credential, &account_id, &[id.to_owned()])
            .await?;
        let blob_id = values
            .first()
            .and_then(|value| value["blobId"].as_str())
            .ok_or_else(|| backend_error("download", "Email/get не вернул blobId"))?;
        self.download_raw(&session, credential, &account_id, blob_id)
            .await
    }

    async fn fetch_older_messages(
        &self,
        _email: &str,
        credential: &str,
        folder_path: &str,
        before: &str,
        limit: usize,
        known: super::KnownBackfillMessages<'_>,
    ) -> Result<Vec<DiscoveredMessage>> {
        if limit == 0 {
            return Ok(Vec::new());
        }
        let session = self.session(credential).await?;
        let account_id = self.mail_account(&session)?;
        if let Some(known) = known.remote_ids {
            // JMAP сравнивает before по receivedAt строго. Включаем пограничную
            // секунду, а уже известные письма отсекаем по идентификатору.
            let before = crate::storage::repo::parse_utc_time(before)
                .and_then(|time| time.checked_add_signed(chrono::TimeDelta::seconds(1)))
                .ok_or_else(|| Error::AccountConfig("JMAP: неверная дата догрузки".into()))?
                .to_rfc3339_opts(chrono::SecondsFormat::Secs, true);
            let page = self
                .query_mailbox(
                    &session,
                    credential,
                    account_id,
                    folder_path,
                    None,
                    (None, Some(&before)),
                )
                .await?;
            let ids = page
                .ids
                .into_iter()
                .filter(|id| !known.contains(id))
                .collect::<Vec<_>>();
            let mut messages = Vec::new();
            for chunk in ids.chunks(limit) {
                let (batch, _) = self
                    .discover_messages(
                        &session,
                        credential,
                        account_id,
                        chunk,
                        Some(folder_path),
                        None,
                    )
                    .await?;
                messages.extend(batch.into_iter().take(limit - messages.len()));
                if messages.len() == limit {
                    break;
                }
            }
            return Ok(messages);
        }
        let before = crate::storage::repo::parse_utc_time(before)
            .ok_or_else(|| Error::AccountConfig("JMAP: неверная дата догрузки".into()))?
            .to_rfc3339_opts(chrono::SecondsFormat::Secs, true);
        let response = self
            .api(
                &session,
                credential,
                vec![json!(["Email/query", {
                    "accountId": account_id,
                    "filter": {"inMailbox": folder_path, "before": before},
                    "sort": [{"property": "receivedAt", "isAscending": false}],
                    "limit": limit
                }, "older"])],
            )
            .await?;
        let ids = required_ids(method_args(&response, "older")?, "ids")?;
        self.discover_messages(
            &session,
            credential,
            account_id,
            &ids,
            Some(folder_path),
            None,
        )
        .await
        .map(|(messages, _)| messages)
    }
}

pub async fn probe_session_url(email: &str) -> Option<String> {
    let domain = email.rsplit('@').next()?.trim().to_ascii_lowercase();
    if domain.is_empty() {
        return None;
    }
    let url = format!("https://{domain}/.well-known/jmap");
    let probe = reqwest::Client::builder()
        .connect_timeout(Duration::from_secs(2))
        .timeout(Duration::from_secs(5))
        .redirect(reqwest::redirect::Policy::limited(3))
        .build()
        .ok()?;
    let response = probe.get(&url).send().await.ok()?;
    let status = response.status();
    let is_jmap_auth = response
        .headers()
        .get(reqwest::header::WWW_AUTHENTICATE)
        .and_then(|value| value.to_str().ok())
        .is_some_and(|value| {
            value.to_ascii_lowercase().contains("basic")
                || value.to_ascii_lowercase().contains("bearer")
        });
    (status.is_success() || (status == reqwest::StatusCode::UNAUTHORIZED && is_jmap_auth))
        .then_some(url)
}

async fn response_json<T: serde::de::DeserializeOwned>(
    response: reqwest::Response,
    scope: &str,
) -> Result<T> {
    let status = response.status();
    let body = response
        .bytes()
        .await
        .map_err(|error| request_error(scope, error))?;
    if !status.is_success() {
        return Err(http_error(
            scope,
            status,
            format!("HTTP {status}: {}", String::from_utf8_lossy(&body)),
        ));
    }
    serde_json::from_slice(&body).map_err(|error| backend_error(scope, error))
}

async fn response_bytes(response: reqwest::Response, scope: &str) -> Result<Vec<u8>> {
    let status = response.status();
    let body = response
        .bytes()
        .await
        .map_err(|error| request_error(scope, error))?;
    if !status.is_success() {
        return Err(http_error(
            scope,
            status,
            format!("HTTP {status}: {}", String::from_utf8_lossy(&body)),
        ));
    }
    Ok(body.to_vec())
}

fn method_response<'a>(response: &'a Value, tag: &str) -> Result<&'a Value> {
    let methods = response["methodResponses"]
        .as_array()
        .ok_or_else(|| backend_error("api", "нет methodResponses"))?;
    let method = methods
        .iter()
        .find(|method| method[2].as_str() == Some(tag))
        .ok_or_else(|| backend_error("api", format!("нет ответа {tag}")))?;
    if method[0].as_str() == Some("error") {
        return Err(backend_error("api", method[1].to_string()));
    }
    Ok(method)
}

fn method_args<'a>(response: &'a Value, tag: &str) -> Result<&'a Value> {
    Ok(&method_response(response, tag)?[1])
}

fn named_method_args<'a>(response: &'a Value, tag: &str, name: &str) -> Result<&'a Value> {
    let method = method_response(response, tag)?;
    if method[0].as_str() != Some(name) {
        return Err(backend_error(name, "сервер вернул другой метод"));
    }
    Ok(&method[1])
}

fn confirm_updated(args: &Value, request: &Value) -> Result<()> {
    let confirmed = args["updated"].as_object();
    if request
        .as_object()
        .into_iter()
        .flat_map(|update| update.keys())
        .any(|id| confirmed.is_none_or(|updated| !updated.contains_key(id)))
    {
        return Err(backend_error(
            "set",
            "сервер не подтвердил изменение запрошенного объекта",
        ));
    }
    Ok(())
}

fn confirm_submission(response: &Value) -> std::result::Result<(), super::SendFailure> {
    let args = named_method_args(response, "submission", "EmailSubmission/set")
        .map_err(super::SendFailure::after_handoff)?;
    if let Err(error) = ensure_set_succeeded(args, "EmailSubmission/set") {
        return Err(
            if args["notCreated"]["send"].is_object() && args["created"]["send"].is_null() {
                super::SendFailure::before_handoff(error)
            } else {
                super::SendFailure::after_handoff(error)
            },
        );
    }
    let id = required_string(&args["created"]["send"], "id")
        .map_err(super::SendFailure::after_handoff)?;
    if id.is_empty() {
        return Err(super::SendFailure::after_handoff(backend_error(
            "submission",
            "сервер вернул пустой идентификатор отправки",
        )));
    }
    Ok(())
}

fn required_string(value: &Value, key: &str) -> Result<String> {
    value[key]
        .as_str()
        .map(str::to_owned)
        .ok_or_else(|| backend_error("response", format!("нет поля {key}")))
}

fn required_ids(value: &Value, key: &str) -> Result<Vec<String>> {
    value[key]
        .as_array()
        .ok_or_else(|| backend_error("response", format!("нет списка {key}")))?
        .iter()
        .map(|value| {
            value
                .as_str()
                .map(str::to_owned)
                .ok_or_else(|| backend_error("response", format!("неверный идентификатор в {key}")))
        })
        .collect()
}

fn string_array(value: &Value) -> Vec<String> {
    value
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|item| item.as_str().map(str::to_owned))
        .collect()
}

fn keyword(keywords: Option<&serde_json::Map<String, Value>>, name: &str) -> bool {
    keywords
        .and_then(|values| values.get(name))
        .and_then(Value::as_bool)
        .unwrap_or(false)
}

fn jmap_role(role: &str) -> Option<FolderRole> {
    match role {
        "inbox" => Some(FolderRole::Inbox),
        "sent" => Some(FolderRole::Sent),
        "drafts" => Some(FolderRole::Drafts),
        "junk" => Some(FolderRole::Spam),
        "trash" => Some(FolderRole::Trash),
        "archive" => Some(FolderRole::Archive),
        _ => None,
    }
}

fn stable_uid(id: &str) -> u32 {
    let digest = Sha256::digest(id.as_bytes());
    u32::from_be_bytes([digest[0], digest[1], digest[2], digest[3]]).max(1)
}

fn url_component(value: &str) -> String {
    url::form_urlencoded::byte_serialize(value.as_bytes()).collect()
}

fn expand_download_url(template: &str, account_id: &str, blob_id: &str) -> String {
    template
        .replace("{accountId}", &url_component(account_id))
        .replace("{blobId}", &url_component(blob_id))
        .replace("{name}", "message.eml")
        .replace("{type}", "message%2Frfc822")
}

fn expand_upload_url(template: &str, account_id: &str) -> String {
    template.replace("{accountId}", &url_component(account_id))
}

fn patch_segment(value: &str) -> String {
    value.replace('~', "~0").replace('/', "~1")
}

fn ensure_set_succeeded(args: &Value, method: &str) -> Result<()> {
    for key in ["notCreated", "notUpdated", "notDestroyed"] {
        if args[key]
            .as_object()
            .is_some_and(|errors| !errors.is_empty())
        {
            return Err(backend_error(method, args[key].to_string()));
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::{
        Json, Router,
        body::Body,
        extract::State,
        http::{Response, StatusCode},
        routing::{get, post},
    };

    #[test]
    fn a_set_reply_must_confirm_each_updated_identifier() {
        let request =
            json!({"first": {"keywords/$seen": true}, "second": {"keywords/$seen": true}});
        assert!(confirm_updated(&json!({"updated": {"first": null}}), &request).is_err());
        assert!(
            confirm_updated(
                &json!({"updated": {"first": null, "second": null}}),
                &request
            )
            .is_ok()
        );
    }

    #[test]
    fn expands_jmap_download_template_safely() {
        assert_eq!(
            expand_download_url(
                "https://mail.example/download/{accountId}/{blobId}/{name}?accept={type}",
                "a/1",
                "b+2"
            ),
            "https://mail.example/download/a%2F1/b%2B2/message.eml?accept=message%2Frfc822"
        );
    }

    #[test]
    fn maps_jmap_roles_and_builds_stable_uids() {
        assert_eq!(jmap_role("junk"), Some(FolderRole::Spam));
        assert_eq!(jmap_role("sent"), Some(FolderRole::Sent));
        assert_eq!(stable_uid("M123"), stable_uid("M123"));
        assert_ne!(stable_uid("M123"), 0);
    }

    #[test]
    fn rejects_plaintext_remote_session_urls() {
        assert!(validate_session_url("http://mail.example/.well-known/jmap").is_err());
        assert!(validate_session_url("http://127.0.0.1:8080/jmap").is_ok());
    }

    #[test]
    fn http_status_defines_the_error_kind() {
        assert_eq!(
            http_error("api", reqwest::StatusCode::UNAUTHORIZED, "x".into()).code(),
            "invalid_credentials"
        );
        assert_eq!(
            http_error("api", reqwest::StatusCode::TOO_MANY_REQUESTS, "x".into()).code(),
            "rate_limited"
        );
        assert_eq!(
            http_error("api", reqwest::StatusCode::SERVICE_UNAVAILABLE, "x".into()).code(),
            "server_unavailable"
        );
        assert_eq!(
            http_error(
                "api",
                reqwest::StatusCode::INTERNAL_SERVER_ERROR,
                "password".into()
            )
            .code(),
            "server_unavailable"
        );
    }

    async fn mock_session(State(base): State<String>) -> Json<Value> {
        Json(json!({
            "capabilities": {CORE: {}, MAIL: {}, SUBMISSION: {}},
            "accounts": {"a1": {"name": "Test", "isPersonal": true, "isReadOnly": false, "accountCapabilities": {MAIL: {}}}},
            "primaryAccounts": {MAIL: "a1", SUBMISSION: "a1"},
            "username": "user@example.test",
            "apiUrl": format!("{base}/api"),
            "downloadUrl": format!("{base}/download/{{accountId}}/{{blobId}}/{{name}}?accept={{type}}"),
            "uploadUrl": format!("{base}/upload/{{accountId}}"),
            "state": "session-1"
        }))
    }

    #[tokio::test]
    async fn email_get_keeps_found_and_explicitly_missing_ids_across_batches() {
        async fn api_batches(Json(request): Json<Value>) -> Json<Value> {
            let call = &request["methodCalls"][0];
            assert_eq!(call[0], "Email/get");
            let ids = call[1]["ids"].as_array().unwrap();
            let final_batch = ids[0] == "email-50";
            assert_eq!(ids.len(), if final_batch { 3 } else { 50 });
            let list = ids
                .iter()
                .filter(|id| **id != "email-50" && **id != "email-52")
                .map(|id| json!({"id":id}))
                .collect::<Vec<_>>();
            let missing = if final_batch {
                vec!["email-52"]
            } else {
                Vec::new()
            };
            Json(
                json!({"methodResponses":[["Email/get",{"accountId":"a1","state":"e1","list":list,"notFound":missing},"emails"]]}),
            )
        }
        let listener = tokio::net::TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0))
            .await
            .unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let app = Router::new()
            .route("/.well-known/jmap", get(mock_session))
            .route("/api", post(api_batches))
            .with_state(base.clone());
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let backend = JmapBackend {
            session_url: format!("{base}/.well-known/jmap"),
            username: "owner@example.test".into(),
        };
        let session = backend.session("sample").await.unwrap();
        let ids = (0..53).map(|id| format!("email-{id}")).collect::<Vec<_>>();
        let (found, state, not_found) = backend
            .get_emails(&session, "sample", "a1", &ids)
            .await
            .unwrap();
        assert_eq!(state, "e1");
        assert_eq!(found.len(), 51);
        assert_eq!(found.last().unwrap()["id"], "email-51");
        assert_eq!(not_found, HashSet::from(["email-52".to_owned()]));
        server.abort();
    }

    #[tokio::test]
    async fn incomplete_submission_response_does_not_confirm_delivery() {
        async fn api_with_missing_submission(Json(request): Json<Value>) -> Json<Value> {
            if request["methodCalls"][0][0] == "EmailSubmission/set" {
                return Json(json!({"methodResponses": [[
                    "EmailSubmission/set", {"accountId": "a1", "newState": "s2"}, "submission"
                ]]}));
            }
            mock_api(Json(request)).await
        }

        let listener = tokio::net::TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0))
            .await
            .unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let app = Router::new()
            .route("/.well-known/jmap", get(mock_session))
            .route("/api", post(api_with_missing_submission))
            .route("/upload/a1", post(mock_upload))
            .with_state(base.clone());
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let backend = JmapBackend {
            session_url: format!("{base}/.well-known/jmap"),
            username: "user@example.test".into(),
        };
        let message = OutgoingMessage {
            from: "user@example.test".into(),
            to: vec!["recipient@example.test".into()],
            subject: "Проверка отправки".into(),
            body_text: "Письмо с неполным ответом сервера".into(),
            ..OutgoingMessage::default()
        };
        assert!(
            backend
                .send(message, "test-password")
                .await
                .unwrap_err()
                .after_handoff
        );
        server.abort();
    }

    async fn mock_api(Json(request): Json<Value>) -> Json<Value> {
        let call = &request["methodCalls"][0];
        let name = call[0].as_str().unwrap_or_default();
        let tag = call[2].as_str().unwrap_or_default();
        let args = match name {
            "Mailbox/get" => json!({
                "accountId": "a1",
                "state": "m1",
                "list": [
                    {"id":"inbox-id","name":"Inbox","role":"inbox","totalEmails":1,"unreadEmails":1},
                    {
                        "id":"archive-id","name":"Archive","role":"archive","totalEmails":0,"unreadEmails":0,
                        "parentId": call[1]["properties"].as_array()
                            .filter(|properties| properties.iter().any(|property| property == "parentId"))
                            .map(|_| "inbox-id")
                    }
                ],
                "notFound": []
            }),
            "Email/query" => {
                let position = call[1]["position"].as_u64().unwrap_or(0);
                let mailbox = call[1]["filter"]["inMailbox"].as_str().unwrap();
                let (ids, total) = match (mailbox, position) {
                    ("large", 0) => ((0..500).map(|i| format!("email-{i}")).collect(), Some(501)),
                    ("large", 500) => (vec!["email-500".to_owned()], Some(501)),
                    ("without-total", 0) => (vec!["email-1".to_owned()], None),
                    ("without-total", 1) => (vec![], None),
                    ("archive-id", 0) => (vec![], Some(0)),
                    ("inbox-id", 0) => (vec!["email-1".to_owned()], Some(1)),
                    _ => panic!("неожиданная страница {mailbox} {position}"),
                };
                let mut args = json!({
                    "accountId": "a1", "queryState": "q1", "canCalculateChanges": true,
                    "position": position, "ids": ids
                });
                if let Some(total) = total {
                    args["total"] = json!(total);
                }
                if tag == "older" {
                    assert_eq!(call[1]["filter"]["before"], "2026-11-25T12:00:00Z");
                    assert_eq!(call[1]["limit"], 10);
                } else if mailbox == "inbox-id" && !call[1]["filter"]["before"].is_null() {
                    assert_eq!(call[1]["filter"]["before"], "2026-11-25T12:00:01Z");
                }
                args
            }
            "Email/changes" => match call[1]["sinceState"].as_str().unwrap() {
                "e1" => json!({
                    "oldState":"e1","newState":"e2","hasMoreChanges":true,
                    "created":["email-1"],"updated":[],"destroyed":[]
                }),
                "e2" => json!({
                    "oldState":"e2","newState":"e3","hasMoreChanges":false,
                    "created":[],"updated":["email-2"],"destroyed":["email-3"]
                }),
                other => panic!("неожиданное состояние {other}"),
            },
            "Email/get" => {
                let email = json!({
                    "id":"email-1", "blobId":"blob-1", "mailboxIds":{"inbox-id":true},
                    "keywords":{"$seen":false,"$flagged":true}, "size":74
                });
                let requested = call[1]["ids"].as_array().into_iter().flatten();
                let list = requested
                    .filter_map(|id| match id.as_str()? {
                        "email-1" => Some(email.clone()),
                        "empty-mailboxes" => Some(json!({"id":"empty-mailboxes","mailboxIds":{}})),
                        "invalid-mailboxes" => {
                            Some(json!({"id":"invalid-mailboxes","mailboxIds":{"inbox-id":false}}))
                        }
                        _ => None,
                    })
                    .collect::<Vec<_>>();
                json!({"accountId": "a1", "state": "e1", "list": list, "notFound": []})
            }
            "Email/import" => json!({
                "accountId":"a1", "oldState":"e1", "newState":"e2",
                "created":{"draft":{"id":"email-sent","blobId":"blob-upload","threadId":"thread-1","size":100}}
            }),
            "Identity/get" => json!({
                "accountId":"a1", "state":"i1", "list":[{"id":"identity-1","name":"User","email":"user@example.test"}], "notFound":[]
            }),
            "EmailSubmission/set" => json!({
                "accountId":"a1", "oldState":"s1", "newState":"s2",
                "created":{"send":{"id":"submission-1"}}
            }),
            "Email/set" => {
                if call[1]["destroy"]
                    .as_array()
                    .is_some_and(|ids| !ids.is_empty())
                {
                    assert_eq!(call[1]["destroy"], json!(["email-1"]));
                    assert_eq!(call[1]["update"], json!({}));
                }
                json!({
                    "accountId":"a1", "oldState":"e1", "newState":"e2",
                    "updated":{"email-1":null}, "notUpdated":{},
                    "destroyed":call[1]["destroy"], "notDestroyed":{}
                })
            }
            _ => json!({"type":"unknownMethod","description":name}),
        };
        let response_name = if matches!(
            name,
            "Mailbox/get"
                | "Email/query"
                | "Email/changes"
                | "Email/get"
                | "Email/import"
                | "Identity/get"
                | "EmailSubmission/set"
                | "Email/set"
        ) {
            name
        } else {
            "error"
        };
        Json(json!({
            "methodResponses": [[response_name, args, tag]],
            "sessionState": "session-1"
        }))
    }

    async fn mock_download() -> Response<Body> {
        Response::builder()
            .status(StatusCode::OK)
            .header("content-type", "message/rfc822")
            .body(Body::from(b"From: sender@example.test\r\nTo: user@example.test\r\nSubject: JMAP\r\nMIME-Version: 1.0\r\nContent-Type: multipart/mixed; boundary=outer\r\n\r\n--outer\r\nContent-Type: text/html; charset=utf-8\r\n\r\n<p><b>Hello</b> from JMAP</p>\r\n--outer\r\nContent-Type: text/plain; name=notes.txt\r\nContent-Disposition: attachment; filename=notes.txt\r\nContent-Transfer-Encoding: base64\r\n\r\nbm90ZXM=\r\n--outer--\r\n".to_vec()))
            .unwrap()
    }

    async fn mock_upload() -> Json<Value> {
        Json(json!({
            "accountId":"a1", "blobId":"blob-upload", "type":"message/rfc822", "size":100
        }))
    }

    #[tokio::test]
    async fn flag_operations_only_send_fields_with_local_intent() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let updates = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let recorded = updates.clone();
        let app = Router::new()
            .route("/jmap", get(mock_session))
            .route(
                "/api",
                post(move |Json(request): Json<Value>| {
                    let recorded = recorded.clone();
                    async move {
                        let call = &request["methodCalls"][0];
                        assert_eq!(call[0], "Email/set");
                        recorded
                            .lock()
                            .unwrap()
                            .push(call[1]["update"]["email-1"].clone());
                        mock_api(Json(request)).await
                    }
                }),
            )
            .with_state(base.clone());
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let backend = JmapBackend {
            session_url: format!("{base}/jmap"),
            username: "user@example.test".into(),
        };
        for payload in [
            json!({"remote_id":"email-1","seen":true,"flagged":false,"sets_seen":true,"sets_flagged":false}),
            json!({"remote_id":"email-1","seen":false,"flagged":true,"sets_seen":false,"sets_flagged":true}),
            json!({"remote_id":"email-1","seen":true,"flagged":true}),
        ] {
            backend
                .apply_operation(
                    "user@example.test",
                    "password",
                    "flag",
                    &payload.to_string(),
                )
                .await
                .unwrap();
        }
        assert_eq!(
            *updates.lock().unwrap(),
            [
                json!({"keywords/$seen":true}),
                json!({"keywords/$flagged":true}),
                json!({"keywords/$seen":true,"keywords/$flagged":true}),
            ]
        );
        server.abort();
    }

    #[tokio::test]
    async fn mailbox_pages_changes_backfill_and_permanent_delete_use_jmap_modes() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let app = Router::new()
            .route("/jmap", get(mock_session))
            .route("/api", post(mock_api))
            .route("/download/{account}/{blob}/{name}", get(mock_download))
            .with_state(base.clone());
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let backend = JmapBackend {
            session_url: format!("{base}/jmap"),
            username: "user@example.test".into(),
        };
        let session = backend.session("password").await.unwrap();
        let policy = ProjectionPolicy {
            cursors: &HashMap::new(),
            body_ids: &HashSet::new(),
            cutoff: None,
            max_body_bytes: 4096,
        };
        for id in ["empty-mailboxes", "invalid-mailboxes"] {
            for projection in [None, Some(&policy)] {
                assert!(
                    backend
                        .discover_messages(
                            &session,
                            "password",
                            "a1",
                            &[id.to_owned()],
                            Some("inbox-id"),
                            projection,
                        )
                        .await
                        .is_err()
                );
            }
        }
        let large = backend
            .query_mailbox(&session, "password", "a1", "large", None, (None, None))
            .await
            .unwrap();
        assert!(large.full);
        assert_eq!(large.ids.len(), 501);
        assert_eq!(large.ids.last().unwrap(), "email-500");
        let no_total = backend
            .query_mailbox(
                &session,
                "password",
                "a1",
                "without-total",
                None,
                (None, None),
            )
            .await
            .unwrap();
        assert!(!no_total.full);
        assert_eq!(no_total.ids, ["email-1"]);
        let (ids, state) = backend
            .email_changes(&session, "password", "a1", Some("e1"))
            .await
            .unwrap();
        assert_eq!(state.as_deref(), Some("e3"));
        assert_eq!(
            ids,
            HashSet::from_iter(["email-1", "email-2", "email-3"].map(str::to_owned))
        );
        let older = backend
            .fetch_older_messages(
                "user@example.test",
                "password",
                "inbox-id",
                "2026-11-25 12:00:00",
                10,
                crate::backend::KnownBackfillMessages::default(),
            )
            .await
            .unwrap();
        assert_eq!(older.len(), 1);
        let known = HashSet::from(["email-1".to_owned()]);
        let older = backend
            .fetch_older_messages(
                "user@example.test",
                "password",
                "inbox-id",
                "2026-11-25 12:00:00",
                10,
                crate::backend::KnownBackfillMessages {
                    remote_ids: Some(&known),
                    ..Default::default()
                },
            )
            .await
            .unwrap();
        assert!(older.is_empty());
        backend
            .apply_operation(
                "user@example.test",
                "password",
                "delete",
                r#"{"remote_id":"email-1","folder_path":"inbox-id"}"#,
            )
            .await
            .unwrap();
        server.abort();
    }

    #[tokio::test]
    async fn archive_policy_filters_metadata_without_losing_the_full_snapshot() {
        let listener = tokio::net::TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0))
            .await
            .unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let filtered = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let queried = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let requests = queried.clone();
        let seen = filtered.clone();
        let app = Router::new()
            .route("/.well-known/jmap", get(mock_session))
            .route(
                "/api",
                post(move |Json(request): Json<Value>| {
                    let seen = seen.clone();
                    let requests = requests.clone();
                    async move {
                        let query = request["methodCalls"][0].clone();
                        if query[0] == "Email/query"
                            && let Some(mailbox) = query[1]["filter"]["inMailbox"].as_str()
                        {
                            requests.lock().unwrap().push(mailbox.to_owned());
                        }
                        let Json(mut response) = mock_api(Json(request)).await;
                        if query[0] == "Email/query"
                            && query[1]["filter"]["inMailbox"] == "inbox-id"
                        {
                            if let Some(after) = query[1]["filter"]["after"].as_str() {
                                assert!(chrono::DateTime::parse_from_rfc3339(after).is_ok());
                                seen.store(true, std::sync::atomic::Ordering::SeqCst);
                            } else {
                                response["methodResponses"][0][1]["ids"] =
                                    json!(["email-1", "old-email"]);
                                response["methodResponses"][0][1]["total"] = json!(2);
                            }
                        }
                        Json(response)
                    }
                }),
            )
            .with_state(base.clone());
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let backend = JmapBackend {
            session_url: format!("{base}/.well-known/jmap"),
            username: "user@example.test".into(),
        };
        let mut cursors: HashMap<_, _> = ["inbox-id", "archive-id"]
            .into_iter()
            .map(|name| {
                (
                    name.to_owned(),
                    FolderSyncCursor {
                        metadata_only: true,
                        ..Default::default()
                    },
                )
            })
            .collect();
        let discovered = backend
            .discover("user@example.test", "password", &cursors, 30)
            .await
            .unwrap();
        assert!(filtered.load(std::sync::atomic::Ordering::SeqCst));
        assert!(
            discovered
                .remote_snapshot
                .unwrap()
                .contains(&"old-email".to_owned())
        );
        assert!(
            !discovered
                .changed_remote_ids
                .contains(&"old-email".to_owned())
        );
        assert_eq!(discovered.messages.len(), 1);
        assert!(!discovered.messages[0].body_fetched);
        queried.lock().unwrap().clear();
        cursors.get_mut("inbox-id").unwrap().refresh_selected = true;
        let targeted = backend
            .discover("user@example.test", "password", &cursors, 30)
            .await
            .unwrap();
        assert_eq!(&*queried.lock().unwrap(), &["inbox-id"]);
        assert!(targeted.remote_snapshot.is_none());
        assert_eq!(targeted.server_remote_ids.len(), 1);
        assert!(
            targeted
                .folders
                .iter()
                .find(|folder| folder.remote_path == "archive-id")
                .unwrap()
                .sync_token
                .is_none()
        );
        server.abort();
    }

    #[tokio::test]
    async fn manual_snapshot_imports_a_move_and_a_flag_change_past_the_first_page() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let app = Router::new()
            .route("/jmap", get(mock_session))
            .route("/api", post(|Json(request): Json<Value>| async move {
                let call = request["methodCalls"][0].clone();
                let Json(mut response) = if call[0] == "Email/query" {
                    assert_eq!(call[1]["filter"]["inMailbox"], "inbox-id");
                    let position = call[1]["position"].as_u64().unwrap();
                    let ids = if position == 0 {
                        std::iter::once("email-1".to_owned()).chain((1..500).map(|id| format!("unchanged-{id}"))).collect::<Vec<_>>()
                    } else {
                        assert_eq!(position, 500);
                        vec!["email-2".into()]
                    };
                    Json(json!({"methodResponses":[["Email/query",{
                        "queryState":"q2","position":position,"total":501,"ids":ids
                    },"query"]]}))
                } else {
                    mock_api(Json(request)).await
                };
                if call[0] == "Email/get" {
                    let ids = call[1]["ids"].as_array().cloned().unwrap_or_default();
                    let old = "2020-01-01T10:00:00Z";
                    let list = ids.into_iter().filter_map(|id| match id.as_str()? {
                        "email-1" => Some(json!({"id":"email-1","mailboxIds":{"inbox-id":true},"subject":"first"})),
                        "email-2" => Some(json!({"id":"email-2","mailboxIds":{"inbox-id":true},"keywords":{"$seen":true}})),
                        "moved-copy" => Some(json!({"id":"moved-copy","mailboxIds":{"archive-id":true},"receivedAt":old})),
                        _ => None,
                    }).collect::<Vec<_>>();
                    response["methodResponses"][0][1]["list"] = json!(list);
                }
                Json(response)
            }))
            .with_state(base.clone());
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let backend = JmapBackend {
            session_url: format!("{base}/jmap"),
            username: "user@example.test".into(),
        };
        let cursors = HashMap::from([(
            "inbox-id".into(),
            FolderSyncCursor {
                metadata_only: true,
                refresh_selected: true,
                known_remote_ids: vec!["moved-copy".into(), "still-unconfirmed".into()],
                sync_token: Some(
                    serde_json::to_string(&JmapCursor {
                        query_state: "q1".into(),
                        email_state: "e1".into(),
                        retention_days: Some(30),
                        archive_pending: false,
                    })
                    .unwrap(),
                ),
                ..Default::default()
            },
        )]);
        let discovery = backend
            .discover("user@example.test", "password", &cursors, 30)
            .await
            .unwrap();
        assert!(
            discovery
                .messages
                .iter()
                .any(|message| message.remote_id.as_deref() == Some("email-2") && message.seen)
        );
        assert!(
            discovery
                .messages
                .iter()
                .any(|message| message.remote_id.as_deref() == Some("moved-copy")
                    && message.folder_path == "archive-id")
        );
        let snapshot = &discovery.server_remote_ids[0].1;
        assert!(snapshot.contains(&"still-unconfirmed".to_owned()));
        assert!(!snapshot.contains(&"moved-copy".to_owned()));
        assert!(
            discovery
                .folders
                .iter()
                .all(|folder| folder.sync_token.is_none())
        );
        server.abort();
    }

    #[tokio::test]
    async fn incomplete_incremental_fetch_preserves_mail_and_replays_the_same_cursor() {
        use std::sync::atomic::{AtomicBool, Ordering};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let complete = std::sync::Arc::new(AtomicBool::new(false));
        let respond = complete.clone();
        let app = Router::new()
            .route("/jmap", get(mock_session))
            .route(
                "/api",
                post(move |Json(request): Json<Value>| {
                    let respond = respond.clone();
                    async move {
                        let call = request["methodCalls"][0].clone();
                        let name = call[0].as_str().unwrap_or_default();
                        let tag = &call[2];
                        let args = match name {
                            "Email/changes" => {
                                assert_eq!(call[1]["sinceState"], "e1");
                                json!({"oldState":"e1","newState":"e2","hasMoreChanges":false,
                            "created":["new"],"updated":["kept","changed"],"destroyed":["deleted"]})
                            }
                            "Email/queryChanges" => {
                                assert_eq!(call[1]["sinceQueryState"], "q1");
                                json!({"newQueryState":"q2","added":[],"removed":[]})
                            }
                            "Email/get" => {
                                assert_eq!(
                                    call[1]["ids"],
                                    json!(["changed", "deleted", "kept", "new"])
                                );
                                let ids = if respond.load(Ordering::SeqCst) {
                                    vec!["changed", "kept", "new"]
                                } else {
                                    vec!["changed"]
                                };
                                let list = ids.into_iter().map(|id| json!({
                            "id": id, "mailboxIds":{"inbox-id":true}, "keywords":{"$seen":true},
                        })).collect::<Vec<_>>();
                                json!({"state":"e2","list":list,"notFound":["deleted"]})
                            }
                            _ => return mock_api(Json(request)).await,
                        };
                        Json(json!({"methodResponses":[[name,args,tag]]}))
                    }
                }),
            )
            .with_state(base.clone());
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let backend = JmapBackend {
            session_url: format!("{base}/jmap"),
            username: "user@example.test".into(),
        };
        let db = crate::storage::repo::test_storage::open_test_db("jmap-incomplete-delta").await;
        let account: i64 = sqlx::query_scalar(
            "INSERT INTO accounts(uuid,email,provider,backend_kind,auth_kind) VALUES('incomplete-delta','test@example.test','generic','jmap','password') RETURNING id",
        ).fetch_one(&db.write_pool).await.unwrap();
        let mut folders = backend
            .discover_folders("user@example.test", "password")
            .await
            .unwrap();
        let original_cursor = serde_json::to_string(&JmapCursor {
            query_state: "q1".into(),
            email_state: "e1".into(),
            retention_days: Some(30),
            archive_pending: false,
        })
        .unwrap();
        for folder in &mut folders {
            folder.sync_token = Some(original_cursor.clone());
        }
        db.save_discovered_folders(account, &folders).await.unwrap();
        db.save_folder_sync_tokens(account, &folders).await.unwrap();
        let originals = ["kept", "changed", "deleted"]
            .into_iter()
            .map(|id| DiscoveredMessage {
                received_at_ms: None,
                uidvalidity: None,
                folder_path: "inbox-id".into(),
                uid: stable_uid(id),
                remote_id: Some(id.into()),
                size: None,
                seen: false,
                flagged: false,
                answered: false,
                draft: false,
                raw: format!(
                    "Message-ID: <{id}@example.test>\r\nSubject: {id}\r\n\r\nCached content"
                )
                .into_bytes(),
                body_fetched: true,
                has_attachments: None,
            })
            .collect::<Vec<_>>();
        db.save_discovered_messages(account, &originals, false)
            .await
            .unwrap();
        let kept: i64 = sqlx::query_scalar("SELECT id FROM messages WHERE remote_id='kept'")
            .fetch_one(&db.pool)
            .await
            .unwrap();
        db.set_messages_pinned(&[kept], true).await.unwrap();

        for finished in [false, true] {
            complete.store(finished, Ordering::SeqCst);
            let cursors = db.folder_sync_cursors(account).await.unwrap();
            let result = backend
                .discover("user@example.test", "password", &cursors, 30)
                .await
                .unwrap();
            assert!(result.remote_snapshot.is_none());
            assert_eq!(
                result
                    .folders
                    .iter()
                    .all(|folder| folder.sync_token.is_some()),
                finished
            );
            db.save_discovered_messages(account, &result.messages, false)
                .await
                .unwrap();
            db.reconcile_exact_remote_projections(
                account,
                &result.messages,
                &result.changed_remote_ids,
                result.remote_snapshot.as_deref(),
                &result.server_remote_ids,
            )
            .await
            .unwrap();
            db.save_folder_sync_tokens(account, &result.folders)
                .await
                .unwrap();
            let ids: Vec<String> =
                sqlx::query_scalar("SELECT remote_id FROM messages ORDER BY remote_id")
                    .fetch_all(&db.pool)
                    .await
                    .unwrap();
            if finished {
                assert_eq!(ids, ["changed", "kept", "new"]);
            } else {
                assert_eq!(ids, ["changed", "kept"]);
            }
            let saved = db.get_message_for_display(kept).await.unwrap();
            assert_eq!(saved.meta.flags.seen, finished);
            assert!(saved.meta.pinned_at.is_some());
            assert!(saved.body_text.unwrap().contains("Cached content"));
        }
        db.close().await;
        server.abort();
    }

    #[tokio::test]
    async fn full_recovery_keeps_an_old_move_until_its_new_projection_is_confirmed() {
        use std::sync::atomic::{AtomicU8, Ordering};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let respond = std::sync::Arc::new(AtomicU8::new(0));
        let toggle = respond.clone();
        let app = Router::new().route("/jmap", get(mock_session)).route("/api", post(move |Json(request): Json<Value>| {
            let toggle = toggle.clone();
            async move {
                let call = request["methodCalls"][0].clone();
                let name = call[0].as_str().unwrap_or_default();
                let tag = &call[2];
                let phase = toggle.load(Ordering::SeqCst);
                let args = match name {
                    "Email/changes" => return Json(json!({"methodResponses":[["error",{"type":"cannotCalculateChanges"},tag]]})),
                    "Email/query" => {
                        let moved = phase < 2 && call[1]["filter"]["inMailbox"] == "archive-id" && call[1]["filter"]["after"].is_null();
                        let ids = if moved { vec!["moved-copy"] } else { Vec::new() };
                        json!({"queryState":"q2","position":0,"total":ids.len(),"ids":ids})
                    }
                    "Email/get" => {
                        let list = if matches!(phase, 0 | 2) && call[1]["ids"] == json!(["moved-copy"]) {
                            vec![json!({"id":"moved-copy","mailboxIds":{"archive-id":true},"receivedAt":"2020-01-01T10:00:00Z"})]
                        } else { Vec::new() };
                        let not_found = if phase == 4 && call[1]["ids"] == json!(["moved-copy"]) { vec!["moved-copy"] } else { Vec::new() };
                        json!({"state":"e-new","list":list,"notFound":not_found})
                    }
                    _ => return mock_api(Json(request)).await,
                };
                Json(json!({"methodResponses":[[name,args,tag]]}))
            }
        })).with_state(base.clone());
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let backend = JmapBackend {
            session_url: format!("{base}/jmap"),
            username: "user@example.test".into(),
        };
        let mut cursors: HashMap<_, _> = ["inbox-id", "archive-id"]
            .into_iter()
            .map(|path| {
                (
                    path.to_owned(),
                    FolderSyncCursor {
                        sync_token: Some(
                            serde_json::to_string(&JmapCursor {
                                query_state: "q1".into(),
                                email_state: "e-old".into(),
                                retention_days: Some(30),
                                archive_pending: false,
                            })
                            .unwrap(),
                        ),
                        metadata_only: true,
                        ..Default::default()
                    },
                )
            })
            .collect();
        cursors
            .get_mut("inbox-id")
            .unwrap()
            .known_remote_ids
            .push("moved-copy".into());
        let result = backend
            .discover("user@example.test", "password", &cursors, 30)
            .await
            .unwrap();
        assert!(
            result
                .messages
                .iter()
                .any(|message| message.remote_id.as_deref() == Some("moved-copy")
                    && message.folder_path == "archive-id")
        );
        assert!(
            result
                .server_remote_ids
                .iter()
                .find(|(path, _)| path == "inbox-id")
                .unwrap()
                .1
                .is_empty()
        );
        respond.store(1, Ordering::SeqCst);
        let retry = backend
            .discover("user@example.test", "password", &cursors, 30)
            .await
            .unwrap();
        assert!(
            retry
                .server_remote_ids
                .iter()
                .find(|(path, _)| path == "inbox-id")
                .unwrap()
                .1
                .contains(&"moved-copy".to_owned())
        );
        assert!(
            retry
                .folders
                .iter()
                .all(|folder| folder.sync_token.is_none())
        );
        // Архив прочитан перед переносом, входящие после: оба снимка
        // пропустили письмо, но Email/get подтвердил новое размещение.
        respond.store(2, Ordering::SeqCst);
        let moved = backend
            .discover("user@example.test", "password", &cursors, 30)
            .await
            .unwrap();
        assert!(
            moved
                .messages
                .iter()
                .any(|message| message.folder_path == "archive-id"
                    && message.remote_id.as_deref() == Some("moved-copy"))
        );
        assert_eq!(moved.remote_snapshot.unwrap(), ["moved-copy"]);
        // Тот же разрыв между чтениями без полного ответа не является удалением.
        respond.store(3, Ordering::SeqCst);
        let incomplete = backend
            .discover("user@example.test", "password", &cursors, 30)
            .await
            .unwrap();
        assert_eq!(incomplete.remote_snapshot.unwrap(), ["moved-copy"]);
        assert!(
            incomplete
                .server_remote_ids
                .iter()
                .any(|(path, ids)| path == "inbox-id" && ids == &["moved-copy"])
        );
        assert!(
            incomplete
                .folders
                .iter()
                .all(|folder| folder.sync_token.is_none())
        );
        // Явное notFound не маскируется удержанием прежнего снимка.
        respond.store(4, Ordering::SeqCst);
        let deleted = backend
            .discover("user@example.test", "password", &cursors, 30)
            .await
            .unwrap();
        assert!(deleted.remote_snapshot.unwrap().is_empty());
        assert!(
            deleted
                .server_remote_ids
                .iter()
                .all(|(_, ids)| ids.is_empty())
        );
        assert_eq!(deleted.changed_remote_ids, ["moved-copy"]);
        server.abort();
    }

    #[tokio::test]
    async fn archive_batches_resume_and_full_recovery_updates_all_known_flags() {
        use std::sync::atomic::{AtomicBool, Ordering};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let fallback = std::sync::Arc::new(AtomicBool::new(false));
        let respond = fallback.clone();
        let app = Router::new().route("/jmap", get(mock_session)).route("/api", post(move |Json(request): Json<Value>| {
            let full = respond.load(Ordering::SeqCst);
            async move {
            let call = request["methodCalls"][0].clone();
            let name = call[0].as_str().unwrap_or_default();
            let tag = &call[2];
            let args = match name {
                "Email/changes" if full => {
                    assert_eq!(call[1]["sinceState"], "e1");
                    return Json(json!({"methodResponses":[["error",{"type":"cannotCalculateChanges"},tag]]}));
                }
                "Email/changes" => json!({"oldState":"e1","newState":"e1","hasMoreChanges":false,"created":[],"updated":[],"destroyed":[]}),
                "Email/queryChanges" => json!({"newQueryState":"q1","added":[],"removed":[]}),
                "Email/query" => {
                    let position = call[1]["position"].as_u64().unwrap() as usize;
                    let total = if call[1]["filter"]["inMailbox"] != "inbox-id" { 0 }
                        else if !call[1]["filter"]["after"].is_null() { 1 } else { 600 };
                    let ids = (position..(position + EMAIL_QUERY_PAGE_SIZE).min(total)).map(|id| format!("archived-{id}")).collect::<Vec<_>>();
                    json!({"queryState":"q1","position":position,"total":total,"ids":ids})
                }
                "Email/get" => {
                    let recent = chrono::Utc::now().to_rfc3339();
                    let list = call[1]["ids"].as_array().into_iter().flatten().map(|id| json!({
                        "id":id,"mailboxIds":{"inbox-id":true},"receivedAt":if id == "archived-0" {recent.as_str()} else {"2020-01-01T10:00:00Z"},"keywords":{"$seen":full}
                    })).collect::<Vec<_>>();
                    json!({"state":if full {"e2"} else {"e1"},"list":list})
                }
                _ => return mock_api(Json(request)).await,
            };
            Json(json!({"methodResponses":[[name,args,tag]]}))
            }
        })).with_state(base.clone());
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let backend = JmapBackend {
            session_url: format!("{base}/jmap"),
            username: "user@example.test".into(),
        };
        let mut cursors: HashMap<_, _> = ["inbox-id", "archive-id"]
            .into_iter()
            .map(|path| {
                (
                    path.to_owned(),
                    FolderSyncCursor {
                        sync_token: Some(
                            serde_json::to_string(&JmapCursor {
                                query_state: "q1".into(),
                                email_state: "e1".into(),
                                retention_days: Some(30),
                                archive_pending: false,
                            })
                            .unwrap(),
                        ),
                        metadata_only: true,
                        ..Default::default()
                    },
                )
            })
            .collect();
        let first = backend
            .discover("user@example.test", "password", &cursors, 0)
            .await
            .unwrap();
        assert_eq!(first.messages.len(), 500);
        for folder in first.folders {
            cursors.get_mut(&folder.remote_path).unwrap().sync_token = folder.sync_token;
        }
        cursors.get_mut("inbox-id").unwrap().known_remote_ids = first
            .messages
            .into_iter()
            .filter_map(|message| message.remote_id)
            .collect();
        let rest = backend
            .discover("user@example.test", "password", &cursors, 0)
            .await
            .unwrap();
        assert_eq!(rest.messages.len(), 100);
        let inbox = rest
            .folders
            .iter()
            .find(|folder| folder.remote_path == "inbox-id")
            .unwrap();
        assert!(
            !serde_json::from_str::<JmapCursor>(inbox.sync_token.as_deref().unwrap())
                .unwrap()
                .archive_pending
        );
        for folder in rest.folders {
            cursors.get_mut(&folder.remote_path).unwrap().sync_token = folder.sync_token;
        }
        cursors
            .get_mut("inbox-id")
            .unwrap()
            .known_remote_ids
            .extend(
                rest.messages
                    .into_iter()
                    .filter_map(|message| message.remote_id),
            );
        fallback.store(true, Ordering::SeqCst);
        // С конечным сроком запрос архива содержит только одно свежее письмо.
        // Прежние 599 остаются в локальном списке и тоже меняются на сервере.
        cursors.insert(
            super::super::UNLISTED_FOLDER_CURSOR.into(),
            FolderSyncCursor {
                bounded_pass: true,
                ..Default::default()
            },
        );
        let first = backend
            .discover("user@example.test", "password", &cursors, 30)
            .await
            .unwrap();
        assert_eq!(first.messages.len(), 500);
        assert!(
            first
                .folders
                .iter()
                .all(|folder| folder.sync_token.is_none())
        );
        cursors.remove(super::super::UNLISTED_FOLDER_CURSOR);
        let background = backend
            .discover("user@example.test", "password", &cursors, 30)
            .await
            .unwrap();
        assert_eq!(background.messages.len(), 600);
        assert!(
            background
                .messages
                .iter()
                .any(
                    |message| message.remote_id.as_deref() == Some("archived-599") && message.seen
                )
        );
        let inbox = background
            .folders
            .iter()
            .find(|folder| folder.remote_path == "inbox-id")
            .unwrap();
        assert_eq!(
            serde_json::from_str::<JmapCursor>(inbox.sync_token.as_deref().unwrap())
                .unwrap()
                .email_state,
            "e2"
        );
        server.abort();
    }

    #[tokio::test]
    async fn discovers_mailbox_and_raw_message_through_jmap() {
        let listener = tokio::net::TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0))
            .await
            .unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let app = Router::new()
            .route("/.well-known/jmap", get(mock_session))
            .route("/api", post(mock_api))
            .route("/download/a1/blob-1/message.eml", get(mock_download))
            .route("/upload/a1", post(mock_upload))
            .with_state(base.clone());
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let backend = JmapBackend {
            session_url: format!("{base}/.well-known/jmap"),
            username: "user@example.test".into(),
        };

        let discovered = backend
            .discover("user@example.test", "app-password", &HashMap::new(), 30)
            .await
            .unwrap();

        let folders = backend
            .discover_folders("user@example.test", "app-password")
            .await
            .unwrap();
        server.abort();
        assert_eq!(discovered.folders.len(), 2);
        assert!(
            discovered
                .folders
                .iter()
                .any(|folder| folder.role == Some(FolderRole::Inbox))
        );
        assert!(
            discovered
                .folders
                .iter()
                .any(|folder| folder.role == Some(FolderRole::Archive))
        );
        assert!(discovered.folders[0].sync_token.is_some());
        for folders in [&discovered.folders, &folders] {
            let archive = folders
                .iter()
                .find(|folder| folder.remote_path == "archive-id")
                .unwrap();
            assert_eq!(archive.parent_remote_path.as_deref(), Some("inbox-id"));
        }
        assert_eq!(discovered.messages.len(), 1);
        assert_eq!(discovered.messages[0].remote_id.as_deref(), Some("email-1"));
        assert!(discovered.messages[0].flagged);
        assert!(
            discovered.messages[0]
                .raw
                .windows(b"<b>Hello</b>".len())
                .any(|window| window == b"<b>Hello</b>")
        );
        assert_eq!(discovered.remote_snapshot, Some(vec!["email-1".into()]));
    }

    #[tokio::test]
    async fn uploads_imports_and_submits_outgoing_message() {
        let listener = tokio::net::TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0))
            .await
            .unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let app = Router::new()
            .route("/.well-known/jmap", get(mock_session))
            .route("/api", post(mock_api))
            .route("/upload/a1", post(mock_upload))
            .with_state(base.clone());
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let backend = JmapBackend {
            session_url: format!("{base}/.well-known/jmap"),
            username: "user@example.test".into(),
        };
        let message = OutgoingMessage {
            from: "user@example.test".into(),
            to: vec!["recipient@example.test".into()],
            cc: Vec::new(),
            bcc: Vec::new(),
            subject: "JMAP send".into(),
            body_text: "Hello".into(),
            body_html: None,
            attachments: Vec::new(),
            ..Default::default()
        };

        backend.send(message, "app-password").await.unwrap();

        server.abort();
    }

    #[tokio::test]
    async fn end_to_end_sync_read_send_move_and_undo() {
        use crate::crypto::{DatabaseKey, StorageCrypto};
        use crate::model::{AuthKind, BackendKind, NewAccount, Provider};
        use crate::storage::Db;
        use std::sync::Arc;

        let listener = tokio::net::TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0))
            .await
            .unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let app = Router::new()
            .route("/.well-known/jmap", get(mock_session))
            .route("/api", post(mock_api))
            .route("/download/a1/blob-1/message.eml", get(mock_download))
            .route("/upload/a1", post(mock_upload))
            .with_state(base.clone());
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let backend = JmapBackend {
            session_url: format!("{base}/.well-known/jmap"),
            username: "user@example.test".into(),
        };
        let root = std::env::temp_dir().join(format!("truemail-jmap-e2e-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&root).unwrap();
        let db = Db::open_with_database_key(
            &root,
            Arc::new(StorageCrypto::from_key([7; 32])),
            &DatabaseKey::from_key([9; 32]),
        )
        .await
        .unwrap();
        db.migrate().await.unwrap();
        let account = db
            .save_account(&NewAccount {
                email: "user@example.test".into(),
                display_name: "JMAP E2E".into(),
                provider: Provider::Generic,
                backend_kind: BackendKind::Jmap,
                auth_kind: AuthKind::AppPassword,
                imap: None,
                smtp: None,
                ews_url: None,
                caldav_url: None,
                carddav_url: None,
                jmap_url: Some(format!("{base}/.well-known/jmap")),
                username: Some("user@example.test".into()),
                secret_ref: "test-keychain-ref".into(),
                color: None,
            })
            .await
            .unwrap();

        let discovery = backend
            .discover("user@example.test", "app-password", &HashMap::new(), 30)
            .await
            .unwrap();
        db.save_discovered_folders(account.id, &discovery.folders)
            .await
            .unwrap();
        db.save_discovered_messages(account.id, &discovery.messages, false)
            .await
            .unwrap();
        db.save_folder_sync_tokens(account.id, &discovery.folders)
            .await
            .unwrap();
        let (message_id,): (i64,) = sqlx::query_as("SELECT id FROM messages WHERE account_id=?")
            .bind(account.id)
            .fetch_one(&db.pool)
            .await
            .unwrap();
        let message = db.get_message(message_id).await.unwrap();
        assert!(
            message
                .body_html
                .as_deref()
                .unwrap()
                .contains("<b>Hello</b>")
        );
        assert_eq!(message.attachments.len(), 1);
        assert_eq!(message.attachments[0].filename, "notes.txt");

        backend
            .send(
                OutgoingMessage {
                    from: "user@example.test".into(),
                    to: vec!["recipient@example.test".into()],
                    cc: Vec::new(),
                    bcc: Vec::new(),
                    subject: "JMAP E2E send".into(),
                    body_text: "Hello".into(),
                    body_html: Some("<b>Hello</b>".into()),
                    attachments: vec![crate::backend::OutgoingAttachment {
                        filename: "answer.txt".into(),
                        mime_type: "text/plain".into(),
                        data: b"answer".to_vec(),
                    }],
                    ..Default::default()
                },
                "app-password",
            )
            .await
            .unwrap();

        let (archive_id,): (i64,) =
            sqlx::query_as("SELECT id FROM folders WHERE account_id=? AND role='archive'")
                .bind(account.id)
                .fetch_one(&db.pool)
                .await
                .unwrap();
        let pending = db
            .queue_message_move(&[message_id], archive_id)
            .await
            .unwrap();
        assert_eq!(
            db.cancel_outbox_operations(&pending.operation_ids)
                .await
                .unwrap(),
            1
        );
        let queued = db
            .queue_message_move(&[message_id], archive_id)
            .await
            .unwrap();
        sqlx::query("UPDATE outbox_ops SET next_attempt_at=datetime('now') WHERE id=?")
            .bind(queued.operation_ids[0])
            .execute(&db.write_pool)
            .await
            .unwrap();
        let operation = db
            .claim_outbox_operations(account.id, 1)
            .await
            .unwrap()
            .remove(0);
        backend
            .apply_operation(
                "user@example.test",
                "app-password",
                &operation.op_kind,
                &operation.payload,
            )
            .await
            .unwrap();
        db.complete_outbox_operation(&operation).await.unwrap();
        let (folder_after,): (i64,) = sqlx::query_as("SELECT folder_id FROM messages WHERE id=?")
            .bind(message_id)
            .fetch_one(&db.pool)
            .await
            .unwrap();
        assert_eq!(folder_after, archive_id);
        assert!(
            db.get_message_for_display(message_id)
                .await
                .unwrap()
                .body_html
                .unwrap()
                .contains("<b>Hello</b>")
        );

        db.close().await;
        server.abort();
        std::fs::remove_dir_all(root).unwrap();
    }
}
