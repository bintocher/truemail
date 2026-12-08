//! Двусторонние операции календаря, контактов и задач: Google Calendar/People
//! REST API и CalDAV/CardDAV (Яндекс и любой другой DAV-совместимый сервер).

use super::dav::{DavAuth, apply_dav_auth, dav_auth_scheme};
use crate::model::{
    Alarm, Attendee, AuthKind, ContactAddress, ContactPhone, Event, EventClass, Provider,
    RsvpResponse, Transp,
};
use crate::{Error, ErrorKind, Result};
use reqwest::{Client, Method, StatusCode};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use url::Url;

/// Провайдеры, к которым применим общий CalDAV/CardDAV-путь записи. Яндекс -
/// не единственный: iCloud, Mail.ru, Outlook (если у него настроен DAV) и
/// generic-серверы читаются и пишутся одинаково, различается только
/// авторизация (см. dav_auth_scheme в dav.rs). Exchange сюда не входит - у
/// него собственный протокол EWS без поддержки записи календаря/контактов
/// через auxiliary.rs.
fn is_dav_provider(provider: Provider) -> bool {
    matches!(
        provider,
        Provider::Yandex
            | Provider::Icloud
            | Provider::Mailru
            | Provider::Outlook
            | Provider::Generic
    )
}

const GOOGLE_CALENDAR_BASE: &str = "https://www.googleapis.com/calendar/v3";
const GOOGLE_PEOPLE_BASE: &str = "https://people.googleapis.com/v1";
const GOOGLE_TASKS_BASE: &str = "https://tasks.googleapis.com/tasks/v1";

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct EventInput {
    pub summary: String,
    pub description: Option<String>,
    /// При редактировании Exchange значение false сохраняет исходное описание.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub update_description: Option<bool>,
    pub location: Option<String>,
    pub dtstart: String,
    pub dtend: Option<String>,
    #[serde(default)]
    pub all_day: bool,
    #[serde(default)]
    pub attendees: Vec<Attendee>,
    #[serde(default)]
    pub alarms: Vec<Alarm>,
    pub rrule: Option<String>,
    pub recurrence_id: Option<String>,
    pub exdates: Option<String>,
    pub rdates: Option<String>,
    pub timezone: Option<String>,
    pub transp: Option<Transp>,
    pub class: Option<EventClass>,
    #[serde(default)]
    pub categories: Vec<String>,
    pub url: Option<String>,
    pub organizer: Option<String>,
    #[serde(default)]
    pub sequence: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ContactInput {
    pub display_name: String,
    pub first_name: Option<String>,
    pub last_name: Option<String>,
    pub organization: Option<String>,
    #[serde(default)]
    pub emails: Vec<String>,
    #[serde(default)]
    pub phones: Vec<ContactPhone>,
    #[serde(default)]
    pub addresses: Vec<ContactAddress>,
}

#[derive(Debug, Clone)]
pub struct RemoteObject<'a> {
    pub uid: Option<&'a str>,
    pub remote_url: Option<&'a str>,
    pub etag: Option<&'a str>,
    pub calendar_snapshot: Option<&'a str>,
}

pub fn verify_edit_version(expected: Option<&str>, current: Option<&str>) -> Result<()> {
    if expected.is_some_and(|version| !version.is_empty() && Some(version) == current) {
        Ok(())
    } else {
        Err(Error::EditConflict)
    }
}

fn backend_error(backend: &str, message: impl Into<String>) -> Error {
    Error::Backend {
        backend: backend.into(),
        message: message.into(),
    }
}

fn http_error(backend: &str, status: reqwest::StatusCode, message: String) -> Error {
    // Код ответа известен здесь напрямую - сохраняем его в поле ошибки
    // вместо того, чтобы потом разбирать текст (G2, error-kinds-and-messages.md).
    let code = Some(status.as_u16());
    match status {
        reqwest::StatusCode::UNAUTHORIZED => {
            Error::classified_backend_with_code(backend, ErrorKind::NeedsReauth, message, code)
        }
        reqwest::StatusCode::FORBIDDEN => {
            Error::classified_backend_with_code(backend, ErrorKind::Forbidden, message, code)
        }
        reqwest::StatusCode::REQUEST_TIMEOUT => {
            Error::classified_backend_with_code(backend, ErrorKind::Timeout, message, code)
        }
        reqwest::StatusCode::TOO_MANY_REQUESTS => Error::RateLimited {
            backend: backend.into(),
            retry_at: chrono::Utc::now() + chrono::Duration::minutes(1),
            message,
            response_code: code,
        },
        _ if status.is_server_error() => Error::classified_backend_with_code(
            backend,
            ErrorKind::ServerUnavailable,
            message,
            code,
        ),
        _ => Error::classified_backend_with_code(backend, ErrorKind::Unknown, message, code),
    }
}

fn client() -> Result<Client> {
    Client::builder()
        .connect_timeout(std::time::Duration::from_secs(10))
        .timeout(std::time::Duration::from_secs(30))
        .redirect(crate::service_url::redirects())
        .build()
        .map_err(|error| backend_error("auxiliary", error.to_string()))
}

fn api_url(base: &str, segments: &[&str]) -> Result<Url> {
    let mut url =
        Url::parse(base).map_err(|error| backend_error("google-url", error.to_string()))?;
    url.path_segments_mut()
        .map_err(|_| backend_error("google-url", "базовый URL нельзя изменить"))?
        .extend(segments);
    Ok(url)
}

async fn google_json(
    method: Method,
    url: Url,
    access_token: &str,
    body: Option<Value>,
    if_match: Option<&str>,
) -> Result<()> {
    let client = client()?;
    let mut request = client
        .request(method, url.clone())
        .bearer_auth(access_token);
    if let Some(body) = body {
        request = request.json(&body);
    }
    if let Some(version) = if_match {
        request = request.header(reqwest::header::IF_MATCH, version);
    }
    let response = request
        .send()
        .await
        .map_err(|error| Error::from_reqwest("google-auxiliary", error))?;
    let status = response.status();
    if !status.is_success() {
        let body = response.text().await.unwrap_or_default();
        if status == StatusCode::PRECONDITION_FAILED
            || (status == StatusCode::BAD_REQUEST
                && serde_json::from_str::<Value>(&body).is_ok_and(|value| {
                    value["error"]["errors"].as_array().is_some_and(|errors| {
                        errors
                            .iter()
                            .any(|error| error["reason"].as_str() == Some("failedPrecondition"))
                    })
                }))
        {
            return Err(Error::EditConflict);
        }
        return Err(http_error(
            "google-auxiliary",
            status,
            format!("{url}: HTTP {status}: {body}"),
        ));
    }
    Ok(())
}

fn google_event_body(input: &EventInput) -> Value {
    let date = |value: &str| {
        if input.all_day {
            json!({"date": value.get(..10).unwrap_or(value)})
        } else {
            let mut date = json!({"dateTime": value});
            if let Some(timezone) = input.timezone.as_deref() {
                date["timeZone"] = json!(timezone);
            }
            date
        }
    };
    let mut body = json!({
        "summary": input.summary,
        "description": input.description,
        "location": input.location,
        "start": date(&input.dtstart),
    });
    body["end"] = input
        .dtend
        .as_deref()
        .map(date)
        .unwrap_or_else(|| date(&input.dtstart));
    body["attendees"] = json!(
        input
            .attendees
            .iter()
            .map(|attendee| json!({
                "email": attendee.email,
                "displayName": attendee.name,
                "optional": attendee.role.as_deref() == Some("OPT-PARTICIPANT"),
                "responseStatus": attendee.partstat.as_deref().map(|value| match value {
                    "NEEDS-ACTION" => "needsAction",
                    "ACCEPTED" => "accepted",
                    "DECLINED" => "declined",
                    "TENTATIVE" => "tentative",
                    other => other,
                }),
            }))
            .collect::<Vec<_>>()
    );
    body["reminders"] = json!({
        "useDefault": false,
        "overrides": input.alarms.iter().map(|alarm| json!({
            "method": if alarm.action.eq_ignore_ascii_case("DISPLAY") {
                "popup".to_owned()
            } else {
                alarm.action.to_ascii_lowercase()
            },
            "minutes": alarm.trigger_minutes,
        })).collect::<Vec<_>>(),
    });
    let mut recurrence = Vec::new();
    if let Some(rrule) = input.rrule.as_ref() {
        recurrence.push(format!("RRULE:{rrule}"));
    }
    if let Some(exdates) = input.exdates.as_ref() {
        recurrence.extend(recurrence_lines("EXDATE", exdates));
    }
    if let Some(rdates) = input.rdates.as_ref() {
        recurrence.extend(recurrence_lines("RDATE", rdates));
    }
    if !recurrence.is_empty() {
        body["recurrence"] = json!(recurrence);
    }
    if let Some(transp) = input.transp {
        body["transparency"] = json!(match transp {
            Transp::Opaque => "opaque",
            Transp::Transparent => "transparent",
        });
    }
    if let Some(class) = input.class {
        body["visibility"] = json!(match class {
            EventClass::Public => "public",
            EventClass::Private => "private",
            EventClass::Confidential => "confidential",
        });
    }
    if !input.categories.is_empty() || input.organizer.is_some() {
        body["extendedProperties"] = json!({"private": {
            "truemailCategories": input.categories.join(","),
            "truemailOrganizer": input.organizer,
        }});
    }
    if let Some(url) = input.url.as_deref() {
        body["source"] = json!({"title": "truemail", "url": url});
    }
    body["sequence"] = json!(input.sequence);
    body
}

fn strip_remote<'a>(value: &'a str, prefix: &str) -> Result<&'a str> {
    value.strip_prefix(prefix).ok_or_else(|| {
        backend_error(
            "auxiliary",
            format!("неизвестный серверный идентификатор: {value}"),
        )
    })
}

async fn write_google_event(
    calendar_source: &str,
    remote: RemoteObject<'_>,
    input: &EventInput,
    access_token: &str,
) -> Result<()> {
    if let Some(list_id) = calendar_source.strip_prefix("google-tasks:") {
        let task_id = remote
            .remote_url
            .map(|value| strip_remote(value, "google-task:"))
            .transpose()?;
        let mut url = api_url(GOOGLE_TASKS_BASE, &["lists", list_id, "tasks"])?;
        let method = if let Some(task_id) = task_id {
            url.path_segments_mut()
                .map_err(|_| backend_error("google-url", "URL задачи нельзя изменить"))?
                .push(task_id);
            Method::PATCH
        } else {
            Method::POST
        };
        return google_json(
            method,
            url,
            access_token,
            Some(json!({
                "title": input.summary,
                "notes": input.description,
                "due": input.dtstart,
            })),
            remote.etag,
        )
        .await;
    }

    let calendar_id = strip_remote(calendar_source, "google-calendar:")?;
    let event_id = remote
        .remote_url
        .map(|value| strip_remote(value, "google-event:"))
        .transpose()?;
    let mut url = api_url(GOOGLE_CALENDAR_BASE, &["calendars", calendar_id, "events"])?;
    let method = if let Some(event_id) = event_id {
        url.path_segments_mut()
            .map_err(|_| backend_error("google-url", "URL события нельзя изменить"))?
            .push(event_id);
        Method::PATCH
    } else {
        Method::POST
    };
    google_json(
        method,
        url,
        access_token,
        Some(google_event_body(input)),
        remote.etag,
    )
    .await
}

async fn delete_google_event(
    calendar_source: &str,
    remote_url: &str,
    access_token: &str,
) -> Result<()> {
    let url = if let Some(list_id) = calendar_source.strip_prefix("google-tasks:") {
        let task_id = strip_remote(remote_url, "google-task:")?;
        api_url(GOOGLE_TASKS_BASE, &["lists", list_id, "tasks", task_id])?
    } else {
        let calendar_id = strip_remote(calendar_source, "google-calendar:")?;
        let event_id = strip_remote(remote_url, "google-event:")?;
        api_url(
            GOOGLE_CALENDAR_BASE,
            &["calendars", calendar_id, "events", event_id],
        )?
    };
    google_json(Method::DELETE, url, access_token, None, None).await
}

fn ical_escape(value: &str) -> String {
    value
        .replace('\\', "\\\\")
        .replace('\n', "\\n")
        .replace(',', "\\,")
        .replace(';', "\\;")
}

fn ical_date(value: &str, all_day: bool) -> String {
    if all_day {
        return value.chars().filter(char::is_ascii_digit).take(8).collect();
    }
    chrono::DateTime::parse_from_rfc3339(value)
        .map(|date| date.to_utc().format("%Y%m%dT%H%M%SZ").to_string())
        .unwrap_or_else(|_| value.to_owned())
}

/// Строки EXDATE/RDATE в формате iCalendar. Форма отдаёт даты как "2026-07-20",
/// а сервер ждёт "20260720" - в прежнем виде DAV отвергал запись или молча терял
/// исключения. Чистые даты и моменты времени в одной строке смешивать нельзя,
/// поэтому они уходят разными строками, а даты помечаются VALUE=DATE.
fn recurrence_lines(name: &str, value: &str) -> Vec<String> {
    let (mut dates, mut moments) = (Vec::new(), Vec::new());
    for item in value
        .split(',')
        .map(str::trim)
        .filter(|item| !item.is_empty())
    {
        if let Ok(date) = chrono::NaiveDate::parse_from_str(item, "%Y-%m-%d") {
            dates.push(date.format("%Y%m%d").to_string());
        } else if let Ok(moment) = chrono::DateTime::parse_from_rfc3339(item) {
            moments.push(moment.to_utc().format("%Y%m%dT%H%M%SZ").to_string());
        } else {
            // Уже компактный вид - пришёл с сервера, оставляем как есть.
            let compact = item.to_ascii_uppercase();
            if compact.len() == 8 && compact.chars().all(|c| c.is_ascii_digit()) {
                dates.push(compact);
            } else {
                moments.push(compact);
            }
        }
    }
    let mut lines = Vec::new();
    if !dates.is_empty() {
        lines.push(format!("{name};VALUE=DATE:{}", dates.join(",")));
    }
    if !moments.is_empty() {
        lines.push(format!("{name}:{}", moments.join(",")));
    }
    lines
}

pub(crate) fn dav_event_body(uid: &str, input: &EventInput) -> String {
    let start_key = if input.all_day {
        "DTSTART;VALUE=DATE"
    } else {
        "DTSTART"
    };
    let end_key = if input.all_day {
        "DTEND;VALUE=DATE"
    } else {
        "DTEND"
    };
    let mut lines = vec![
        "BEGIN:VCALENDAR".to_owned(),
        "VERSION:2.0".to_owned(),
        "PRODID:-//truemail//EN".to_owned(),
        "BEGIN:VEVENT".to_owned(),
        format!("UID:{}", ical_escape(uid)),
        format!("{start_key}:{}", ical_date(&input.dtstart, input.all_day)),
        format!("SUMMARY:{}", ical_escape(&input.summary)),
    ];
    if let Some(end) = &input.dtend {
        lines.push(format!("{end_key}:{}", ical_date(end, input.all_day)));
    }
    if let Some(description) = &input.description {
        lines.push(format!("DESCRIPTION:{}", ical_escape(description)));
    }
    if let Some(location) = &input.location {
        lines.push(format!("LOCATION:{}", ical_escape(location)));
    }
    if let Some(rrule) = &input.rrule {
        lines.push(format!("RRULE:{rrule}"));
    }
    if let Some(recurrence_id) = &input.recurrence_id {
        let property = if input.all_day {
            "RECURRENCE-ID;VALUE=DATE"
        } else {
            "RECURRENCE-ID"
        };
        lines.push(format!("{property}:{}", ical_escape(recurrence_id)));
    }
    if let Some(exdates) = &input.exdates {
        lines.extend(recurrence_lines("EXDATE", exdates));
    }
    if let Some(rdates) = &input.rdates {
        lines.extend(recurrence_lines("RDATE", rdates));
    }
    if let Some(timezone) = &input.timezone {
        lines.push(format!("X-WR-TIMEZONE:{}", ical_escape(timezone)));
    }
    if let Some(transp) = input.transp {
        lines.push(format!(
            "TRANSP:{}",
            match transp {
                Transp::Opaque => "OPAQUE",
                Transp::Transparent => "TRANSPARENT",
            }
        ));
    }
    if let Some(class) = input.class {
        lines.push(format!(
            "CLASS:{}",
            match class {
                EventClass::Public => "PUBLIC",
                EventClass::Private => "PRIVATE",
                EventClass::Confidential => "CONFIDENTIAL",
            }
        ));
    }
    if !input.categories.is_empty() {
        lines.push(format!(
            "CATEGORIES:{}",
            input
                .categories
                .iter()
                .map(|value| ical_escape(value))
                .collect::<Vec<_>>()
                .join(",")
        ));
    }
    if let Some(url) = &input.url {
        lines.push(format!("URL:{}", ical_escape(url)));
    }
    if let Some(organizer) = &input.organizer {
        lines.push(format!("ORGANIZER:mailto:{}", ical_escape(organizer)));
    }
    lines.push(format!("SEQUENCE:{}", input.sequence));
    for attendee in &input.attendees {
        let mut params = Vec::new();
        if let Some(name) = &attendee.name {
            params.push(format!("CN=\"{}\"", ical_escape(name).replace('"', "\\\"")));
        }
        if let Some(role) = &attendee.role {
            params.push(format!("ROLE={role}"));
        }
        if let Some(partstat) = &attendee.partstat {
            params.push(format!("PARTSTAT={partstat}"));
        }
        if attendee.rsvp {
            params.push("RSVP=TRUE".into());
        }
        let params = if params.is_empty() {
            String::new()
        } else {
            format!(";{}", params.join(";"))
        };
        lines.push(format!(
            "ATTENDEE{params}:mailto:{}",
            ical_escape(&attendee.email)
        ));
    }
    for alarm in &input.alarms {
        lines.extend([
            "BEGIN:VALARM".into(),
            format!("ACTION:{}", alarm.action),
            format!("TRIGGER:-PT{}M", alarm.trigger_minutes.max(0)),
            "DESCRIPTION:Reminder".into(),
            "END:VALARM".into(),
        ]);
    }
    lines.extend([
        "END:VEVENT".to_owned(),
        "END:VCALENDAR".to_owned(),
        String::new(),
    ]);
    lines.join("\r\n")
}

/// PUT/DELETE ресурса CalDAV/CardDAV с ETag-прекондициями (If-None-Match
/// при создании, If-Match при изменении). Работает для любого DAV-сервера,
/// не только для Яндекса - разница только в auth (см. DavAuth в dav.rs).
async fn dav_write(
    method: Method,
    url: &str,
    auth: &DavAuth,
    content_type: Option<&str>,
    body: Option<String>,
    etag: Option<&str>,
    create: bool,
) -> Result<()> {
    let client = client()?;
    let checked_url = crate::service_url::parse(url)?;
    let mut request = apply_dav_auth(client.request(method, checked_url), auth.scheme, auth);
    if let Some(content_type) = content_type {
        request = request.header("Content-Type", content_type);
    }
    if create {
        request = request.header("If-None-Match", "*");
    } else if let Some(etag) = etag {
        request = request.header("If-Match", etag);
    }
    if let Some(body) = body {
        request = request.body(body);
    }
    let response = request
        .send()
        .await
        .map_err(|error| backend_error("dav-write", error.to_string()))?;
    let status = response.status();
    if !status.is_success() {
        let body = response.text().await.unwrap_or_default();
        return Err(http_error(
            "dav-write",
            status,
            format!("HTTP {status}: {body}"),
        ));
    }
    Ok(())
}

async fn write_dav_event(
    calendar_source: &str,
    remote: RemoteObject<'_>,
    input: &EventInput,
    auth: &DavAuth,
) -> Result<()> {
    let create = remote.remote_url.is_none();
    let uid = remote
        .uid
        .map(str::to_owned)
        .unwrap_or_else(|| uuid::Uuid::new_v4().to_string());
    let url = match remote.remote_url {
        Some(url) => url.to_owned(),
        None => Url::parse(calendar_source)
            .and_then(|base| base.join(&format!("{uid}.ics")))
            .map(String::from)
            .map_err(|error| backend_error("dav-caldav", error.to_string()))?,
    };
    crate::service_url::resolve(calendar_source, &url)?;
    let (body, etag) = if create {
        (dav_event_body(&uid, input), None)
    } else {
        let checked = crate::service_url::parse(&url)?;
        let response = apply_dav_auth(client()?.get(checked), auth.scheme, auth)
            .send()
            .await
            .map_err(|error| Error::from_reqwest("caldav", error))?;
        let status = response.status();
        if !status.is_success() {
            return Err(Error::from_http_status(
                "caldav",
                status.as_u16(),
                "Не удалось прочитать календарное событие",
            ));
        }
        let etag = response
            .headers()
            .get(reqwest::header::ETAG)
            .and_then(|v| v.to_str().ok())
            .filter(|value| value.starts_with('"') && value.ends_with('"'))
            .ok_or_else(|| {
                Error::AccountConfig(
                    "Сервер не вернул версию события. Без неё запись может затереть чужую правку"
                        .into(),
                )
            })?
            .to_owned();
        let original = response
            .text()
            .await
            .map_err(|error| Error::from_reqwest("caldav", error))?;
        if let Some(snapshot) = remote.calendar_snapshot {
            if snapshot.replace("\r\n", "\n").trim_end()
                != original.replace("\r\n", "\n").trim_end()
            {
                return Err(Error::EditConflict);
            }
        } else {
            verify_edit_version(remote.etag, Some(&etag))?;
        }
        (replace_dav_event(&original, &uid, input)?, Some(etag))
    };
    dav_write(
        Method::PUT,
        &url,
        auth,
        Some("text/calendar; charset=utf-8"),
        Some(body),
        etag.as_deref(),
        create,
    )
    .await
}

fn replace_dav_event(original: &str, uid: &str, input: &EventInput) -> Result<String> {
    let invalid =
        || Error::AccountConfig("Не удалось однозначно найти встречу в календарном файле".into());
    let mut normalized = input.clone();
    if normalized.recurrence_id.is_some() {
        normalized.rrule = None;
        normalized.exdates = None;
        normalized.rdates = None;
    }
    let replacement = dav_event_body(uid, &normalized);
    let replacement = replacement
        .strip_prefix("BEGIN:VCALENDAR\r\nVERSION:2.0\r\nPRODID:-//truemail//EN\r\n")
        .and_then(|raw| raw.strip_suffix("END:VCALENDAR\r\n"))
        .ok_or_else(invalid)?;
    let original = original.replace("\r\n", "\n").replace('\n', "\r\n");
    let mut start = None;
    let mut target = None;
    let mut master_found = false;
    let mut calendar_end = None;
    let mut offset = 0;
    for line in original.split_inclusive("\r\n") {
        let end = offset + line.len();
        match line.trim_end_matches("\r\n").to_ascii_uppercase().as_str() {
            "BEGIN:VEVENT" => {
                if start.replace(offset).is_some() {
                    return Err(invalid());
                }
            }
            "END:VEVENT" => {
                let begin = start.take().ok_or_else(invalid)?;
                let component = &original[begin..end];
                if super::dav::prop(component, "UID").as_deref() == Some(uid) {
                    let occurrence = super::dav::prop(component, "RECURRENCE-ID");
                    master_found |= occurrence.is_none();
                    if occurrence == input.recurrence_id && target.replace((begin, end)).is_some() {
                        return Err(invalid());
                    }
                }
            }
            "END:VCALENDAR" if calendar_end.is_some() => return Err(invalid()),
            "END:VCALENDAR" => calendar_end = Some(offset),
            _ => {}
        }
        offset = end;
    }
    if start.is_some() {
        return Err(invalid());
    }
    let calendar_end = calendar_end.ok_or_else(invalid)?;
    let (begin, end) = target
        .or_else(|| {
            (master_found && input.recurrence_id.is_some()).then_some((calendar_end, calendar_end))
        })
        .ok_or_else(invalid)?;
    if end > calendar_end {
        return Err(invalid());
    }
    let replacement = if begin == end {
        replacement.to_owned()
    } else {
        keep_unedited_event_fields(&original[begin..end], replacement)
    };
    Ok(format!(
        "{}{replacement}{}",
        &original[..begin],
        &original[end..]
    ))
}

fn keep_unedited_event_fields(original: &str, replacement: &str) -> String {
    let original = original.replace("\r\n ", "").replace("\r\n\t", "");
    let mut nested = 0;
    let mut untouched = Vec::new();
    let mut recurrence = None;
    for line in original.lines().skip(1) {
        let key = line
            .split([':', ';'])
            .next()
            .unwrap_or_default()
            .to_ascii_uppercase();
        if key == "BEGIN" {
            nested += 1;
            continue;
        }
        if key == "END" {
            if nested == 0 {
                break;
            }
            nested -= 1;
            continue;
        }
        if nested != 0 {
            continue;
        }
        if key == "RECURRENCE-ID" {
            recurrence = Some(line);
            continue;
        }
        if !matches!(
            key.as_str(),
            "UID"
                | "DTSTART"
                | "DTEND"
                | "DURATION"
                | "SUMMARY"
                | "DESCRIPTION"
                | "LOCATION"
                | "RRULE"
                | "EXDATE"
                | "RDATE"
                | "X-WR-TIMEZONE"
                | "TRANSP"
                | "CLASS"
                | "CATEGORIES"
                | "URL"
                | "ORGANIZER"
                | "SEQUENCE"
                | "ATTENDEE"
                | "DTSTAMP"
        ) {
            untouched.push(line);
        }
    }
    let mut fields = replacement
        .lines()
        .filter(|line| *line != "END:VEVENT")
        .map(|line| {
            if line.starts_with("RECURRENCE-ID") {
                recurrence.unwrap_or(line)
            } else {
                line
            }
        })
        .collect::<Vec<_>>();
    fields.extend(untouched);
    fields.extend(["END:VEVENT", ""]);
    fields.join("\r\n")
}

#[cfg(test)]
#[test]
fn editing_an_occurrence_preserves_the_series_and_the_other_occurrence() {
    let original = "BEGIN:VCALENDAR\r\nBEGIN:VTIMEZONE\r\nTZID:Somewhere\r\nEND:VTIMEZONE\r\nBEGIN:VEVENT\r\nUID:s\r\nRRULE:FREQ=DAILY\r\nSUMMARY:Main\r\nEND:VEVENT\r\nBEGIN:VEVENT\r\nUID:s\r\nRECURRENCE-ID:20261127T090000Z\r\nSUMMARY:Old\r\nEND:VEVENT\r\nBEGIN:VEVENT\r\nUID:s\r\nRECURRENCE-ID:20261128T090000Z\r\nSUMMARY:Other\r\nEND:VEVENT\r\nEND:VCALENDAR\r\n";
    let input = EventInput {
        summary: "Edited".into(),
        dtstart: "2026-11-27T10:00:00Z".into(),
        recurrence_id: Some("20261127T090000Z".into()),
        ..Default::default()
    };
    let edited = replace_dav_event(original, "s", &input).unwrap();
    assert!(edited.contains("SUMMARY:Edited"));
    assert!(!edited.contains("SUMMARY:Old"));
    for line in [
        "SUMMARY:Main",
        "SUMMARY:Other",
        "TZID:Somewhere",
        "RRULE:FREQ=DAILY",
    ] {
        assert!(edited.contains(line));
    }
    assert_eq!(edited.matches("BEGIN:VEVENT").count(), 3);
}

/// Создать или изменить событие/задачу на сервере.
pub async fn write_event(
    provider: Provider,
    auth_kind: AuthKind,
    email: &str,
    access_token: &str,
    calendar_source: &str,
    remote: RemoteObject<'_>,
    input: &EventInput,
) -> Result<()> {
    match provider {
        Provider::Gmail => write_google_event(calendar_source, remote, input, access_token).await,
        provider if is_dav_provider(provider) => {
            let auth = DavAuth::new(dav_auth_scheme(provider, auth_kind), email, access_token);
            write_dav_event(calendar_source, remote, input, &auth).await
        }
        _ => Err(backend_error(
            "auxiliary",
            "изменение календаря для провайдера не поддерживается",
        )),
    }
}

/// Удалить событие/задачу на сервере.
pub async fn delete_event(
    provider: Provider,
    auth_kind: AuthKind,
    email: &str,
    access_token: &str,
    calendar_source: &str,
    remote_url: &str,
    etag: Option<&str>,
) -> Result<()> {
    match provider {
        Provider::Gmail => delete_google_event(calendar_source, remote_url, access_token).await,
        provider if is_dav_provider(provider) => {
            let auth = DavAuth::new(dav_auth_scheme(provider, auth_kind), email, access_token);
            dav_write(Method::DELETE, remote_url, &auth, None, None, etag, false).await
        }
        _ => Err(backend_error(
            "auxiliary",
            "удаление события для провайдера не поддерживается",
        )),
    }
}

/// Клонировать участников события, заменив PARTSTAT своей записи на ответ
/// пользователя. RSVP не трогаем - решение, нужен ли ответ вообще, приняла
/// приглашающая сторона, отвечающий его не меняет.
pub(crate) fn updated_attendees(
    attendees: &[Attendee],
    own_email: &str,
    response: RsvpResponse,
) -> Vec<Attendee> {
    attendees
        .iter()
        .cloned()
        .map(|mut attendee| {
            if attendee.email.eq_ignore_ascii_case(own_email) {
                attendee.partstat = Some(response.partstat().to_owned());
            }
            attendee
        })
        .collect()
}

/// Превратить сохранённое событие в EventInput для повторной записи на
/// сервер (используется при ответе на приглашение - PUT своей копии с
/// обновлённым PARTSTAT участника, см. respond_to_event в mod.rs).
pub(crate) fn event_to_input(event: &Event, attendees: Vec<Attendee>) -> EventInput {
    EventInput {
        summary: event.summary.clone(),
        description: event.description.clone(),
        update_description: None,
        location: event.location.clone(),
        dtstart: event.dtstart.clone(),
        dtend: event.dtend.clone(),
        all_day: event.all_day,
        attendees,
        alarms: event.alarms.clone(),
        rrule: event.rrule.clone(),
        recurrence_id: event.recurrence_id.clone(),
        exdates: event.exdates.clone(),
        rdates: event.rdates.clone(),
        timezone: event.timezone.clone(),
        transp: event.transp,
        class: event.class,
        categories: event.categories.clone(),
        url: event.url.clone(),
        organizer: event.organizer.clone(),
        sequence: event.sequence,
    }
}

fn google_response_status(value: &str) -> &'static str {
    match value {
        "ACCEPTED" => "accepted",
        "DECLINED" => "declined",
        "TENTATIVE" => "tentative",
        _ => "needsAction",
    }
}

/// Ответить на приглашение в Google Calendar: events.patch с обновлённым
/// responseStatus своего участника и sendUpdates=all - Google сам разошлёт
/// уведомление организатору, отдельного письма отправлять не нужно. Патч
/// заменяет весь список attendees целиком (частичное обновление элемента
/// массива Calendar API не поддерживает), поэтому здесь нужен полный список
/// с уже применённым своим ответом (см. updated_attendees).
pub(crate) async fn respond_to_google_event(
    calendar_source: &str,
    remote_url: &str,
    attendees: &[Attendee],
    access_token: &str,
) -> Result<()> {
    let calendar_id = strip_remote(calendar_source, "google-calendar:")?;
    let event_id = strip_remote(remote_url, "google-event:")?;
    let mut url = api_url(
        GOOGLE_CALENDAR_BASE,
        &["calendars", calendar_id, "events", event_id],
    )?;
    url.query_pairs_mut().append_pair("sendUpdates", "all");
    let body = json!({
        "attendees": attendees.iter().map(|attendee| json!({
            "email": attendee.email,
            "displayName": attendee.name,
            "responseStatus": attendee.partstat.as_deref().map(google_response_status),
        })).collect::<Vec<_>>(),
    });
    google_json(Method::PATCH, url, access_token, Some(body), None).await
}

/// Собрать iMIP REPLY (RFC 5546) - вложение письма-ответа на приглашение для
/// провайдеров без серверной рассылки (CalDAV/Yandex). В VEVENT нарочно
/// остаётся только строка ATTENDEE самого отвечающего - REPLY это ответ
/// только за себя, весь список участников исходного события сюда не кладут.
/// UID, ORGANIZER и SEQUENCE переносятся из исходного события без изменений,
/// DTSTAMP - момент отправки ответа.
pub(crate) fn imip_reply_body(
    uid: &str,
    organizer: &str,
    sequence: i64,
    attendee: &Attendee,
) -> String {
    let dtstamp = chrono::Utc::now().format("%Y%m%dT%H%M%SZ").to_string();
    let mut params = vec![format!(
        "PARTSTAT={}",
        attendee.partstat.as_deref().unwrap_or("NEEDS-ACTION")
    )];
    if let Some(name) = &attendee.name {
        params.push(format!("CN=\"{}\"", ical_escape(name).replace('"', "\\\"")));
    }
    let lines = vec![
        "BEGIN:VCALENDAR".to_owned(),
        "VERSION:2.0".to_owned(),
        "PRODID:-//truemail//EN".to_owned(),
        "METHOD:REPLY".to_owned(),
        "BEGIN:VEVENT".to_owned(),
        format!("UID:{uid}"),
        format!("DTSTAMP:{dtstamp}"),
        format!("SEQUENCE:{sequence}"),
        format!("ORGANIZER:mailto:{}", ical_escape(organizer)),
        format!(
            "ATTENDEE;{}:mailto:{}",
            params.join(";"),
            ical_escape(&attendee.email)
        ),
        "END:VEVENT".to_owned(),
        "END:VCALENDAR".to_owned(),
        String::new(),
    ];
    lines.join("\r\n")
}

fn google_contact_body(
    input: &ContactInput,
    revision: Option<super::google_services::GoogleContactRevision>,
) -> Value {
    let mut body = json!({
        "names": [{
            "displayName": input.display_name,
            "givenName": input.first_name,
            "familyName": input.last_name,
        }],
        "emailAddresses": input.emails.iter().map(|email| json!({"value": email})).collect::<Vec<_>>(),
        "phoneNumbers": input.phones.iter().map(|phone| json!({"value": phone.remote_value(), "type": phone.kind.as_deref().unwrap_or("other")})).collect::<Vec<_>>(),
        "organizations": input.organization.as_ref().map(|name| vec![json!({"name": name})]).unwrap_or_default(),
        "addresses": input.addresses.iter().filter(|address| !address.is_empty()).map(|address| json!({
            "type": address.kind.as_deref().unwrap_or("other"),
            "streetAddress": address.street,
            "city": address.city,
            "region": address.region,
            "postalCode": address.postal_code,
            "country": address.country,
        })).collect::<Vec<_>>(),
    });
    if let Some(revision) = revision {
        if let Some(etag) = revision.etag {
            body["etag"] = json!(etag);
        }
        body["metadata"] = json!({"sources":[revision.source]});
    }
    body
}

async fn write_google_contact(
    remote: RemoteObject<'_>,
    input: &ContactInput,
    access_token: &str,
) -> Result<()> {
    let revision = remote
        .remote_url
        .map(|_| {
            remote
                .etag
                .and_then(|version| serde_json::from_str(version).ok())
                .ok_or(Error::EditConflict)
        })
        .transpose()?;
    let (method, url) = if let Some(remote_url) = remote.remote_url {
        let resource = strip_remote(remote_url, "google-contact:")?;
        let segments: Vec<&str> = resource.split('/').collect();
        let mut url = api_url(GOOGLE_PEOPLE_BASE, &segments)?;
        let path = format!("{}:updateContact", url.path());
        url.set_path(&path);
        url.query_pairs_mut()
            .append_pair(
                "updatePersonFields",
                "names,emailAddresses,phoneNumbers,organizations,addresses",
            )
            .append_pair(
                "personFields",
                "names,emailAddresses,phoneNumbers,organizations,addresses",
            );
        (Method::PATCH, url)
    } else {
        let mut url = Url::parse(&format!("{GOOGLE_PEOPLE_BASE}/people:createContact"))
            .map_err(|error| backend_error("google-contacts", error.to_string()))?;
        url.query_pairs_mut().append_pair(
            "personFields",
            "names,emailAddresses,phoneNumbers,organizations,addresses",
        );
        (Method::POST, url)
    };
    google_json(
        method,
        url,
        access_token,
        Some(google_contact_body(input, revision)),
        None,
    )
    .await
}

pub(crate) fn dav_contact_body(uid: &str, input: &ContactInput) -> String {
    let mut lines = vec![
        "BEGIN:VCARD".to_owned(),
        "VERSION:3.0".to_owned(),
        format!("UID:{uid}"),
        format!("FN:{}", ical_escape(&input.display_name)),
        format!(
            "N:{};{};;;",
            ical_escape(input.last_name.as_deref().unwrap_or("")),
            ical_escape(input.first_name.as_deref().unwrap_or(""))
        ),
    ];
    if let Some(organization) = &input.organization {
        lines.push(format!("ORG:{}", ical_escape(organization)));
    }
    lines.extend(
        input
            .emails
            .iter()
            .map(|email| format!("EMAIL;TYPE=INTERNET:{}", ical_escape(email))),
    );
    lines.extend(input.phones.iter().map(|phone| {
        let number = ical_escape(phone.number.trim());
        let value = match phone
            .extension
            .as_deref()
            .filter(|value| !value.trim().is_empty())
        {
            Some(extension) => format!("{number};ext={}", ical_escape(extension.trim())),
            None => number,
        };
        format!(
            "TEL;TYPE={}:{}",
            phone.kind.as_deref().unwrap_or("OTHER").to_uppercase(),
            value
        )
    }));
    lines.extend(
        input
            .addresses
            .iter()
            .filter(|address| !address.is_empty())
            .map(|address| {
                format!(
                    "ADR;TYPE={}:{}",
                    address.kind.as_deref().unwrap_or("other").to_uppercase(),
                    vcard_adr_value(address)
                )
            }),
    );
    lines.extend(["END:VCARD".to_owned(), String::new()]);
    lines.join("\r\n")
}

/// Значение ADR из RFC 6350: семь компонент через точку с запятой, первые две
/// (почтовый ящик и расширенный адрес) всегда пустые - модель их не хранит.
/// Разделители ставим сами, а внутри каждой компоненты точки с запятой и
/// запятые экранируются (ical_escape), иначе адрес "дом 1, корп. 2" разъехался
/// бы по чужим позициям.
pub(crate) fn vcard_adr_value(address: &ContactAddress) -> String {
    let part = |value: &Option<String>| {
        value
            .as_deref()
            .map(str::trim)
            .map(ical_escape)
            .unwrap_or_default()
    };
    format!(
        ";;{};{};{};{};{}",
        part(&address.street),
        part(&address.city),
        part(&address.region),
        part(&address.postal_code),
        part(&address.country)
    )
}

/// Создать или изменить контакт. Для нового CardDAV-контакта `collection_url`
/// должен указывать на найденную адресную книгу.
pub async fn write_contact(
    provider: Provider,
    auth_kind: AuthKind,
    email: &str,
    access_token: &str,
    collection_url: Option<&str>,
    remote: RemoteObject<'_>,
    input: &ContactInput,
) -> Result<()> {
    match provider {
        Provider::Gmail => write_google_contact(remote, input, access_token).await,
        provider if is_dav_provider(provider) => {
            let auth = DavAuth::new(dav_auth_scheme(provider, auth_kind), email, access_token);
            let create = remote.remote_url.is_none();
            let uid = remote
                .uid
                .map(str::to_owned)
                .unwrap_or_else(|| uuid::Uuid::new_v4().to_string());
            let url = match remote.remote_url {
                Some(url) => url.to_owned(),
                None => {
                    let collection = collection_url.ok_or_else(|| {
                        backend_error(
                            "dav-carddav",
                            "адресная книга ещё не обнаружена; сначала выполните синхронизацию",
                        )
                    })?;
                    Url::parse(collection)
                        .and_then(|base| base.join(&format!("{uid}.vcf")))
                        .map(String::from)
                        .map_err(|error| backend_error("dav-carddav", error.to_string()))?
                }
            };
            dav_write(
                Method::PUT,
                &url,
                &auth,
                Some("text/vcard; charset=utf-8"),
                Some(dav_contact_body(&uid, input)),
                remote.etag,
                create,
            )
            .await
        }
        _ => Err(backend_error(
            "auxiliary",
            "изменение контактов для провайдера не поддерживается",
        )),
    }
}

/// Удалить контакт на сервере.
pub async fn delete_contact(
    provider: Provider,
    auth_kind: AuthKind,
    email: &str,
    access_token: &str,
    remote_url: &str,
    etag: Option<&str>,
) -> Result<()> {
    match provider {
        Provider::Gmail => {
            let resource = strip_remote(remote_url, "google-contact:")?;
            let segments: Vec<&str> = resource.split('/').collect();
            let mut url = api_url(GOOGLE_PEOPLE_BASE, &segments)?;
            let path = format!("{}:deleteContact", url.path());
            url.set_path(&path);
            google_json(Method::DELETE, url, access_token, None, None).await
        }
        provider if is_dav_provider(provider) => {
            let auth = DavAuth::new(dav_auth_scheme(provider, auth_kind), email, access_token);
            dav_write(Method::DELETE, remote_url, &auth, None, None, etag, false).await
        }
        _ => Err(backend_error(
            "auxiliary",
            "удаление контакта для провайдера не поддерживается",
        )),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn google_http_status_defines_the_error_kind() {
        assert_eq!(
            http_error("google", reqwest::StatusCode::UNAUTHORIZED, "x".into()).code(),
            "needs_reauth"
        );
        assert_eq!(
            http_error("google", reqwest::StatusCode::TOO_MANY_REQUESTS, "x".into()).code(),
            "rate_limited"
        );
        assert_eq!(
            http_error(
                "google",
                reqwest::StatusCode::SERVICE_UNAVAILABLE,
                "x".into()
            )
            .code(),
            "server_unavailable"
        );
    }

    #[test]
    fn recurrence_lines_use_icalendar_format() {
        // Форма отдаёт даты как "2026-07-20" - в таком виде сервер запись
        // отвергал. Даты и моменты времени должны уходить разными строками.
        let lines = recurrence_lines("EXDATE", "2026-07-20, 2026-07-21T10:00:00+03:00");
        assert_eq!(
            lines,
            vec![
                "EXDATE;VALUE=DATE:20260720".to_owned(),
                "EXDATE:20260721T070000Z".to_owned(),
            ]
        );
        // Значение, пришедшее с сервера, остаётся как есть.
        assert_eq!(
            recurrence_lines("RDATE", "20260722T090000Z"),
            vec!["RDATE:20260722T090000Z".to_owned()]
        );
    }

    #[test]
    fn builds_writable_google_event_body() {
        let body = google_event_body(&EventInput {
            summary: "Demo".into(),
            description: None,
            location: None,
            dtstart: "2026-07-14T10:00:00+03:00".into(),
            dtend: Some("2026-07-14T11:00:00+03:00".into()),
            all_day: false,
            attendees: vec![Attendee {
                email: "guest@example.test".into(),
                name: Some("Guest".into()),
                role: Some("REQ-PARTICIPANT".into()),
                partstat: Some("ACCEPTED".into()),
                rsvp: false,
            }],
            alarms: vec![Alarm {
                trigger_minutes: 10,
                action: "POPUP".into(),
            }],
            rrule: Some("FREQ=WEEKLY;BYDAY=MO".into()),
            timezone: Some("Europe/Moscow".into()),
            transp: Some(Transp::Transparent),
            class: Some(EventClass::Private),
            categories: vec!["Team".into()],
            url: Some("https://example.test/meeting".into()),
            organizer: Some("owner@example.test".into()),
            sequence: 2,
            ..EventInput::default()
        });
        assert_eq!(body["summary"], "Demo");
        assert_eq!(body["start"]["dateTime"], "2026-07-14T10:00:00+03:00");
        assert_eq!(body["start"]["timeZone"], "Europe/Moscow");
        assert_eq!(body["recurrence"][0], "RRULE:FREQ=WEEKLY;BYDAY=MO");
        assert_eq!(body["attendees"][0]["email"], "guest@example.test");
        assert_eq!(body["reminders"]["overrides"][0]["minutes"], 10);
        assert_eq!(body["visibility"], "private");
        assert_eq!(
            body["extendedProperties"]["private"]["truemailCategories"],
            "Team"
        );
    }

    #[test]
    fn builds_vcard_address_with_escaped_components() {
        let body = dav_contact_body(
            "uid-1",
            &ContactInput {
                display_name: "Иван".into(),
                first_name: None,
                last_name: None,
                organization: None,
                emails: Vec::new(),
                phones: Vec::new(),
                addresses: vec![
                    ContactAddress {
                        kind: Some("home".into()),
                        street: Some("ул. Ленина, 1; корп. 2".into()),
                        city: Some("Москва".into()),
                        region: None,
                        postal_code: Some("101000".into()),
                        country: Some("Россия".into()),
                    },
                    // Полупустой адрес обязан сохранить позиции всех семи
                    // компонент, иначе город при чтении окажется в регионе.
                    ContactAddress {
                        city: Some("Казань".into()),
                        ..ContactAddress::default()
                    },
                    // Пустой адрес в vCard не уходит.
                    ContactAddress::default(),
                ],
            },
        );
        assert!(
            body.contains("ADR;TYPE=HOME:;;ул. Ленина\\, 1\\; корп. 2;Москва;;101000;Россия\r\n")
        );
        assert!(body.contains("ADR;TYPE=OTHER:;;;Казань;;;\r\n"));
        assert_eq!(body.matches("ADR;").count(), 2);
    }

    #[test]
    fn builds_rfc5545_event_for_yandex() {
        let body = dav_event_body(
            "uid",
            &EventInput {
                summary: "A, B".into(),
                description: None,
                location: None,
                dtstart: "2026-07-14T10:00:00Z".into(),
                dtend: None,
                all_day: false,
                attendees: vec![Attendee {
                    email: "guest@example.test".into(),
                    name: Some("Guest".into()),
                    role: Some("REQ-PARTICIPANT".into()),
                    partstat: Some("NEEDS-ACTION".into()),
                    rsvp: true,
                }],
                alarms: vec![Alarm {
                    trigger_minutes: 15,
                    action: "DISPLAY".into(),
                }],
                rrule: Some("FREQ=DAILY;COUNT=3".into()),
                exdates: Some("20260715T100000Z".into()),
                timezone: Some("Europe/Moscow".into()),
                organizer: Some("owner@example.test".into()),
                sequence: 4,
                ..EventInput::default()
            },
        );
        assert!(body.contains("SUMMARY:A\\, B"));
        assert!(body.contains("DTSTART:20260714T100000Z"));
        assert!(body.contains("RRULE:FREQ=DAILY;COUNT=3"));
        assert!(body.contains("ATTENDEE;CN=\"Guest\";ROLE=REQ-PARTICIPANT;PARTSTAT=NEEDS-ACTION;RSVP=TRUE:mailto:guest@example.test"));
        assert!(body.contains("TRIGGER:-PT15M"));
        assert!(body.contains("ORGANIZER:mailto:owner@example.test"));
    }

    #[test]
    fn imip_reply_has_single_attendee_and_preserves_uid_and_sequence() {
        let attendee = Attendee {
            email: "user@example.test".into(),
            name: Some("User".into()),
            role: Some("REQ-PARTICIPANT".into()),
            partstat: Some("ACCEPTED".into()),
            rsvp: true,
        };
        let body = imip_reply_body("event-uid-1", "owner@example.test", 3, &attendee);
        assert!(body.contains("METHOD:REPLY"));
        assert!(body.contains("UID:event-uid-1"));
        assert!(body.contains("SEQUENCE:3"));
        assert!(body.contains("ORGANIZER:mailto:owner@example.test"));
        assert_eq!(body.matches("ATTENDEE").count(), 1);
        assert!(body.contains("PARTSTAT=ACCEPTED"));
        assert!(body.contains("mailto:user@example.test"));
    }

    #[test]
    fn updated_attendees_only_touches_own_partstat_case_insensitively() {
        let attendees = vec![
            Attendee {
                email: "User@Example.Test".into(),
                name: None,
                role: Some("REQ-PARTICIPANT".into()),
                partstat: Some("NEEDS-ACTION".into()),
                rsvp: true,
            },
            Attendee {
                email: "other@example.test".into(),
                name: None,
                role: Some("REQ-PARTICIPANT".into()),
                partstat: Some("ACCEPTED".into()),
                rsvp: false,
            },
        ];
        let updated = updated_attendees(&attendees, "user@example.test", RsvpResponse::Declined);
        assert_eq!(updated[0].partstat.as_deref(), Some("DECLINED"));
        assert_eq!(updated[1].partstat.as_deref(), Some("ACCEPTED"));
    }
}
