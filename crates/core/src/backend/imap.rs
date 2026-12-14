//! Синхронизация почты через IMAP с OAuth2.

use crate::model::{FolderRole, Security, infer_folder_role};
use crate::{Error, ErrorKind, Result};
use async_imap::{Authenticator, types::Name, types::NameAttribute};
use futures::TryStreamExt;
use imap_proto::{AttributeValue, MailboxDatum, Response, ResponseCode, Status};
use std::collections::HashMap;
use std::sync::Arc;
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::net::TcpStream;
use tokio_rustls::{
    TlsConnector,
    rustls::{ClientConfig, RootCertStore, pki_types::ServerName},
};

#[derive(Debug, Clone)]
pub struct DiscoveredFolder {
    pub remote_path: String,
    pub display_name: String,
    pub role: Option<FolderRole>,
    pub role_inferred: bool,
    pub counts_known: bool,
    /// The parent's remote path, if the provider reports a parent.
    pub parent_remote_path: Option<String>,
    pub unread_count: i64,
    pub total_count: i64,
    pub uidvalidity: Option<u32>,
    pub uidnext: Option<u32>,
    pub highestmodseq: Option<u64>,
    pub sync_token: Option<String>,
}

#[derive(Debug, Clone, Default)]
pub struct FolderSyncCursor {
    pub uidvalidity: Option<u32>,
    pub first_uid: Option<u32>,
    pub last_uid: Option<u32>,
    pub known_uids: Vec<u32>,
    pub known_remote_ids: Vec<String>,
    pub highestmodseq: Option<u64>,
    pub sync_token: Option<String>,
    pub force_imap_snapshot: bool,
    pub refresh_selected: bool,
    pub bounded_pass: bool,
    pub metadata_only: bool,
    pub cache_body_bytes: Option<u64>,
    pub retention_days: Option<i64>,
}

#[derive(Debug, Clone)]
pub struct DiscoveredFlagUpdate {
    pub folder_path: String,
    pub uid: u32,
    pub seen: bool,
    pub flagged: bool,
    pub answered: bool,
    pub draft: bool,
}

#[derive(Debug)]
pub struct DiscoveredMessage {
    pub received_at_ms: Option<i64>,
    pub folder_path: String,
    pub uid: u32,
    pub uidvalidity: Option<u32>,
    pub remote_id: Option<String>,
    pub size: Option<u32>,
    pub seen: bool,
    pub flagged: bool,
    pub answered: bool,
    pub draft: bool,
    pub raw: Vec<u8>,
    /// `false` означает лёгкую проекцию заголовков/preview: полный MIME будет
    /// лениво загружен при открытии письма.
    pub body_fetched: bool,
    /// Признак вложений от сервера. `None` - сервер его не сообщил, тогда
    /// признак берётся из разбора сырого письма
    /// (ews-lightweight-message-fetch.md, S-007).
    pub has_attachments: Option<bool>,
}

#[derive(Debug, Clone, Copy)]
pub struct ImapUid<'a> {
    pub uid: u32,
    pub uidvalidity: Option<u32>,
    pub message_id: Option<&'a str>,
}

type OAuthSession = async_imap::Session<tokio_rustls::client::TlsStream<TcpStream>>;
const MESSAGE_FETCH_ITEMS: &str = "(UID BODY.PEEK[] FLAGS RFC822.SIZE INTERNALDATE)";
const MESSAGE_PREVIEW_ITEMS: &str =
    "(UID BODY.PEEK[HEADER] BODY.PEEK[TEXT]<0.2048> FLAGS RFC822.SIZE INTERNALDATE)";
/// Число заголовков в одной проверке дат при догрузке архива.
const ARCHIVE_DATE_BATCH: usize = 512;

fn uid_set(uids: &[u32]) -> String {
    let mut sorted = uids.to_vec();
    sorted.sort_unstable();
    sorted.dedup();
    let mut ranges = Vec::new();
    let mut index = 0;
    while index < sorted.len() {
        let start = sorted[index];
        let mut end = start;
        while index + 1 < sorted.len() && sorted[index + 1] == end.saturating_add(1) {
            index += 1;
            end = sorted[index];
        }
        if start == end {
            ranges.push(start.to_string());
        } else {
            ranges.push(format!("{start}:{end}"));
        }
        index += 1;
    }
    ranges.join(",")
}

async fn require_missing_uids_vanished<
    S: AsyncRead + AsyncWrite + Unpin + std::fmt::Debug + Send,
>(
    session: &mut async_imap::Session<S>,
    pending: std::collections::HashSet<u32>,
) -> Result<()> {
    if pending.is_empty() {
        return Ok(());
    }
    let ids = pending.into_iter().collect::<Vec<_>>();
    // Удаление между SEARCH и FETCH допустимо. Перепроверяем существование
    // только тех писем, которых не было в ответе.
    let remaining = session
        .uid_search(format!("UID {}", uid_set(&ids)))
        .await
        .map_err(|error| Error::Backend {
            backend: "imap-search".into(),
            message: error.to_string(),
        })?;
    if remaining.is_empty() {
        Ok(())
    } else {
        Err(Error::Backend {
            backend: "imap-fetch".into(),
            message: "Сервер не вернул часть запрошенных писем".into(),
        })
    }
}

async fn select_qresync<S: AsyncRead + AsyncWrite + Unpin + std::fmt::Debug + Send>(
    session: &mut async_imap::Session<S>,
    mailbox_name: &str,
    uidvalidity: u32,
    highestmodseq: u64,
    known_uids: &[u32],
) -> Result<(
    async_imap::types::Mailbox,
    Vec<u32>,
    Vec<DiscoveredFlagUpdate>,
)> {
    if mailbox_name.contains(['\r', '\n']) {
        return Err(Error::Backend {
            backend: "imap-qresync".into(),
            message: "недопустимое имя mailbox".into(),
        });
    }
    let quoted_mailbox = format!(
        "\"{}\"",
        mailbox_name.replace('\\', "\\\\").replace('"', "\\\"")
    );
    let known = uid_set(known_uids);
    let command =
        format!("SELECT {quoted_mailbox} (QRESYNC ({uidvalidity} {highestmodseq} {known}))");
    let request_id = session
        .run_command(command)
        .await
        .map_err(|error| Error::Backend {
            backend: "imap-qresync".into(),
            message: error.to_string(),
        })?;
    let mut mailbox = async_imap::types::Mailbox::default();
    let mut vanished = Vec::new();
    let mut flag_updates = Vec::new();
    loop {
        let response = session
            .read_response()
            .await
            .map_err(|error| Error::Backend {
                backend: "imap-qresync".into(),
                message: error.to_string(),
            })?
            .ok_or_else(|| Error::Backend {
                backend: "imap-qresync".into(),
                message: "сервер закрыл соединение во время SELECT QRESYNC".into(),
            })?;
        match response.parsed() {
            Response::MailboxData(MailboxDatum::Exists(value)) => mailbox.exists = *value,
            Response::MailboxData(MailboxDatum::Recent(value)) => mailbox.recent = *value,
            Response::Data {
                code: Some(code), ..
            } => match code {
                ResponseCode::UidValidity(value) => mailbox.uid_validity = Some(*value),
                ResponseCode::UidNext(value) => mailbox.uid_next = Some(*value),
                ResponseCode::HighestModSeq(value) => mailbox.highest_modseq = Some(*value),
                ResponseCode::Unseen(value) => mailbox.unseen = Some(*value),
                _ => {}
            },
            Response::Vanished { uids, .. } => {
                for range in uids {
                    vanished.extend(range.clone());
                }
            }
            Response::Fetch(_, attributes) => {
                let uid = attributes.iter().find_map(|attribute| match attribute {
                    AttributeValue::Uid(uid) => Some(*uid),
                    _ => None,
                });
                let flags = attributes.iter().find_map(|attribute| match attribute {
                    AttributeValue::Flags(flags) => Some(flags),
                    _ => None,
                });
                if let (Some(uid), Some(flags)) = (uid, flags) {
                    flag_updates.push(DiscoveredFlagUpdate {
                        folder_path: mailbox_name.to_owned(),
                        uid,
                        seen: flags.iter().any(|flag| flag.eq_ignore_ascii_case("\\Seen")),
                        flagged: flags
                            .iter()
                            .any(|flag| flag.eq_ignore_ascii_case("\\Flagged")),
                        answered: flags
                            .iter()
                            .any(|flag| flag.eq_ignore_ascii_case("\\Answered")),
                        draft: flags
                            .iter()
                            .any(|flag| flag.eq_ignore_ascii_case("\\Draft")),
                    });
                }
            }
            Response::Done {
                tag,
                status,
                information,
                ..
            } if tag == &request_id => {
                if *status == Status::Ok {
                    vanished.sort_unstable();
                    vanished.dedup();
                    return Ok((mailbox, vanished, flag_updates));
                }
                return Err(Error::Backend {
                    backend: "imap-qresync".into(),
                    message: information
                        .as_deref()
                        .unwrap_or("SELECT QRESYNC отклонён сервером")
                        .to_owned(),
                });
            }
            _ => {}
        }
    }
}

#[derive(Debug)]
pub struct SkippedFolder {
    pub name: String,
    pub kind: ErrorKind,
}

#[derive(Debug, Default)]
pub struct ImapDiscovery {
    pub folders: Vec<DiscoveredFolder>,
    pub messages: Vec<DiscoveredMessage>,
    pub server_uids: Vec<(String, Vec<u32>)>,
    pub server_remote_ids: Vec<(String, Vec<String>)>,
    pub reset_folders: Vec<String>,
    /// Complete set of remote IDs, when the provider returned a full snapshot.
    pub remote_snapshot: Option<Vec<String>>,
    /// Remote IDs whose folder projections may have changed in this delta.
    pub changed_remote_ids: Vec<String>,
    /// Flag-only changes returned by IMAP CONDSTORE without downloading MIME bodies.
    pub flag_updates: Vec<DiscoveredFlagUpdate>,
    /// Exact expunged UIDs reported by QRESYNC VANISHED, scoped per mailbox.
    pub deleted_uids: Vec<(String, Vec<u32>)>,
    /// Причина пропуска каждой папки, определённая в проходе транспорта.
    pub skipped_folders: Vec<SkippedFolder>,
    pub retain_folder_paths: Vec<String>,
}

struct OAuth2<'a> {
    email: &'a str,
    access_token: &'a str,
}

impl Authenticator for OAuth2<'_> {
    type Response = Vec<u8>;

    fn process(&mut self, _challenge: &[u8]) -> Self::Response {
        format!(
            "user={}\u{1}auth=Bearer {}\u{1}\u{1}",
            self.email, self.access_token
        )
        .into_bytes()
    }
}

/// TLS-конфиг строим один раз и переиспользуем: системные корневые сертификаты
/// не меняются в рамках сессии, а грузились они при каждом IMAP-подключении
/// (десятки раз в минуту из-за IDLE/поллинга) - это было и дорого, и шумело в лог.
/// Настройки TLS для узла, сертификат которого человек решил не проверять
/// (issue #118). Подпись сервера принимается любая, поэтому соединение с
/// таким узлом можно подменить - решение принимает только человек и только
/// для своего ящика.
fn insecure_tls_client_config() -> Arc<ClientConfig> {
    static CONFIG: std::sync::OnceLock<Arc<ClientConfig>> = std::sync::OnceLock::new();
    CONFIG
        .get_or_init(|| {
            #[derive(Debug)]
            struct AcceptAnyServer(Arc<tokio_rustls::rustls::crypto::CryptoProvider>);

            impl tokio_rustls::rustls::client::danger::ServerCertVerifier for AcceptAnyServer {
                fn verify_server_cert(
                    &self,
                    _end_entity: &tokio_rustls::rustls::pki_types::CertificateDer<'_>,
                    _intermediates: &[tokio_rustls::rustls::pki_types::CertificateDer<'_>],
                    _server_name: &ServerName<'_>,
                    _ocsp: &[u8],
                    _now: tokio_rustls::rustls::pki_types::UnixTime,
                ) -> std::result::Result<
                    tokio_rustls::rustls::client::danger::ServerCertVerified,
                    tokio_rustls::rustls::Error,
                > {
                    Ok(tokio_rustls::rustls::client::danger::ServerCertVerified::assertion())
                }

                fn verify_tls12_signature(
                    &self,
                    message: &[u8],
                    cert: &tokio_rustls::rustls::pki_types::CertificateDer<'_>,
                    dss: &tokio_rustls::rustls::DigitallySignedStruct,
                ) -> std::result::Result<
                    tokio_rustls::rustls::client::danger::HandshakeSignatureValid,
                    tokio_rustls::rustls::Error,
                > {
                    tokio_rustls::rustls::crypto::verify_tls12_signature(
                        message,
                        cert,
                        dss,
                        &self.0.signature_verification_algorithms,
                    )
                }

                fn verify_tls13_signature(
                    &self,
                    message: &[u8],
                    cert: &tokio_rustls::rustls::pki_types::CertificateDer<'_>,
                    dss: &tokio_rustls::rustls::DigitallySignedStruct,
                ) -> std::result::Result<
                    tokio_rustls::rustls::client::danger::HandshakeSignatureValid,
                    tokio_rustls::rustls::Error,
                > {
                    tokio_rustls::rustls::crypto::verify_tls13_signature(
                        message,
                        cert,
                        dss,
                        &self.0.signature_verification_algorithms,
                    )
                }

                fn supported_verify_schemes(&self) -> Vec<tokio_rustls::rustls::SignatureScheme> {
                    self.0.signature_verification_algorithms.supported_schemes()
                }
            }

            // Провайдер берём тот, что уже установлен процессом: свой
            // второй привёл бы к разным наборам шифров на разных соединениях.
            let provider = tokio_rustls::rustls::crypto::CryptoProvider::get_default()
                .cloned()
                .unwrap_or_else(|| {
                    Arc::new(tokio_rustls::rustls::crypto::aws_lc_rs::default_provider())
                });
            let mut config = ClientConfig::builder()
                .dangerous()
                .with_custom_certificate_verifier(Arc::new(AcceptAnyServer(provider)))
                .with_no_client_auth();
            config.enable_sni = true;
            Arc::new(config)
        })
        .clone()
}

fn tls_client_config() -> Arc<ClientConfig> {
    static CONFIG: std::sync::OnceLock<Arc<ClientConfig>> = std::sync::OnceLock::new();
    CONFIG
        .get_or_init(|| {
            let native = rustls_native_certs::load_native_certs();
            for error in native.errors {
                tracing::warn!(%error, "не удалось загрузить часть системных TLS-сертификатов");
            }
            let mut roots = RootCertStore::empty();
            let (added, ignored) = roots.add_parsable_certificates(native.certs);
            tracing::debug!(added, ignored, "загружены системные TLS-сертификаты");
            roots.extend(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
            Arc::new(
                ClientConfig::builder()
                    .with_root_certificates(roots)
                    .with_no_client_auth(),
            )
        })
        .clone()
}

async fn connect_oauth(host: &str, email: &str, access_token: &str) -> Result<OAuthSession> {
    // Почта по OAuth идёт к известным серверам с настоящим сертификатом:
    // выключать проверку тут нечему и незачем.
    let client = connect_tls_client(host, 993, Security::Ssl, false).await?;
    let auth = OAuth2 {
        email,
        access_token,
    };
    let session = client
        .authenticate("XOAUTH2", auth)
        .await
        .map_err(|(error, _)| imap_error("imap-auth", error.to_string()))?;
    Ok(session)
}

async fn connect_password(
    host: &str,
    port: u16,
    security: Security,
    username: &str,
    password: &str,
    tls_insecure: bool,
) -> Result<OAuthSession> {
    let client = connect_tls_client(host, port, security, tls_insecure).await?;
    client
        .login(username, password)
        .await
        .map_err(|(error, _)| imap_error("imap-auth", error.to_string()))
}

/// Вид транспортной ошибки по её тексту: обрыв соединения и истечение времени
/// ожидания узнаются одинаково на любом шаге - при рукопожатии, входе и
/// обычных командах. `None` значит, что текст ни о чём не говорит и вид
/// решает вызывающая сторона по тому, на каком шаге отказ случился.
fn transport_error_kind(text: &str) -> Option<ErrorKind> {
    if text.contains("timed out") || text.contains("timeout") || text.contains("тайм-аут") {
        return Some(ErrorKind::Timeout);
    }
    if [
        "connection reset",
        "connection lost",
        "broken pipe",
        "unexpected eof",
        "10054",
        "соединение разорвано",
        "сервер закрыл соединение",
        "принудительно разорвал",
    ]
    .iter()
    .any(|marker| text.contains(marker))
    {
        return Some(ErrorKind::NetworkUnavailable);
    }
    None
}

/// async-imap не предоставляет отдельный тип для отказа LOGIN и обрыва.
/// Временная эвристика остается внутри ядра и наружу отдается только код.
fn imap_error(backend: &str, message: String) -> Error {
    let text = message.to_ascii_lowercase();
    let kind = if backend.contains("auth")
        && [
            "authenticationfailed",
            "authentication failed",
            "invalid credentials",
            "login failed",
            "authenticate failed",
        ]
        .iter()
        .any(|marker| text.contains(marker))
    {
        ErrorKind::InvalidCredentials
    } else {
        transport_error_kind(&text).unwrap_or(ErrorKind::Unknown)
    };
    Error::classified_backend(backend, kind, message)
}

async fn connect_tls_client(
    host: &str,
    port: u16,
    security: Security,
    tls_insecure: bool,
) -> Result<async_imap::Client<tokio_rustls::client::TlsStream<TcpStream>>> {
    if security == Security::None {
        return Err(Error::AccountConfig(
            "незашифрованный IMAP не поддерживается; выберите SSL/TLS или STARTTLS".into(),
        ));
    }
    let tcp = tokio::time::timeout(
        std::time::Duration::from_secs(20),
        TcpStream::connect((host, port)),
    )
    .await
    .map_err(|_| Error::classified_backend("imap", ErrorKind::Timeout, "тайм-аут подключения"))??;
    // TCP keepalive держит канал живым на уровне ОС, чтобы простаивающее IDLE
    // не закрывалось промежуточным NAT по таймауту неактивности.
    {
        let keepalive = socket2::TcpKeepalive::new()
            .with_time(std::time::Duration::from_secs(45))
            .with_interval(std::time::Duration::from_secs(15));
        if let Err(error) = socket2::SockRef::from(&tcp).set_tcp_keepalive(&keepalive) {
            tracing::debug!(%error, "не удалось включить TCP keepalive для IMAP");
        }
    }
    // Решение принял владелец ящика, и оно доехало сюда вместе с настройками
    // его сервера: соседний ящик на том же сервере проверяется как обычно.
    let config = if tls_insecure {
        tracing::warn!(%host, "сертификат сервера не проверяется по решению пользователя");
        insecure_tls_client_config()
    } else {
        tls_client_config()
    };
    let server_name = ServerName::try_from(host.to_owned()).map_err(|e| Error::Backend {
        backend: "imap".into(),
        message: e.to_string(),
    })?;
    let tcp = if security == Security::Starttls {
        let mut client = async_imap::Client::new(tcp);
        client
            .read_response()
            .await
            .map_err(|error| Error::Backend {
                backend: "imap".into(),
                message: error.to_string(),
            })?
            .ok_or_else(|| Error::Backend {
                backend: "imap".into(),
                message: "сервер закрыл соединение".into(),
            })?;
        client
            .run_command_and_check_ok("STARTTLS", None)
            .await
            .map_err(|error| Error::Backend {
                backend: "imap-starttls".into(),
                message: error.to_string(),
            })?;
        client.into_inner()
    } else {
        tcp
    };
    let tls = TlsConnector::from(config)
        .connect(server_name, tcp)
        .await
        .map_err(|error| {
            // Рукопожатие обрывается не только из-за сертификата: сервер
            // закрывает соединение (os error 10054) и не дожидается ответа.
            // Пока любой отказ этого шага звался ошибкой сертификата,
            // человеку показывали "не удалось проверить сертификат сервера",
            // а настоящая причина оставалась только в подробностях (#115).
            let message = error.to_string();
            let kind = transport_error_kind(&message.to_ascii_lowercase())
                .unwrap_or(ErrorKind::CertificateError);
            Error::classified_backend("imap-tls", kind, message)
        })?;
    let mut client = async_imap::Client::new(tls);
    if security == Security::Ssl {
        client
            .read_response()
            .await
            .map_err(|e| Error::Backend {
                backend: "imap".into(),
                message: e.to_string(),
            })?
            .ok_or_else(|| Error::Backend {
                backend: "imap".into(),
                message: "сервер закрыл соединение".into(),
            })?;
    }
    Ok(client)
}

fn sent_mailbox_candidate(remote_path: &str, special_use_sent: bool) -> bool {
    if special_use_sent {
        return true;
    }
    let display_name = decode_modified_utf7(remote_path).unwrap_or_else(|| remote_path.to_owned());
    infer_folder_role(remote_path, &display_name) == Some(FolderRole::Sent)
}

fn mime_message_id(raw: &[u8]) -> Option<String> {
    raw.split(|byte| *byte == b'\n')
        .map(|line| {
            std::str::from_utf8(line)
                .unwrap_or_default()
                .trim_end_matches('\r')
        })
        .take_while(|line| !line.is_empty())
        .find_map(|line| {
            let (name, value) = line.split_once(':')?;
            name.eq_ignore_ascii_case("Message-ID")
                .then(|| value.trim().to_owned())
        })
        .filter(|value| !value.is_empty() && !value.contains(['\r', '\n']))
}

async fn append_sent<S>(mut session: async_imap::Session<S>, raw: &[u8]) -> Result<()>
where
    S: AsyncRead + AsyncWrite + Unpin + std::fmt::Debug + Send,
{
    let ready = tokio::time::timeout(std::time::Duration::from_secs(30), async {
        let names: Vec<Name> = session
            .list(Some(""), Some("*"))
            .await
            .map_err(|error| Error::Backend {
                backend: "imap-sent-list".into(),
                message: error.to_string(),
            })?
            .try_collect()
            .await
            .map_err(|error| Error::Backend {
                backend: "imap-sent-list".into(),
                message: error.to_string(),
            })?;
        let sent = names
            .iter()
            .find(|name| {
                name.attributes()
                    .iter()
                    .any(|attribute| matches!(attribute, NameAttribute::Sent))
            })
            .or_else(|| {
                names
                    .iter()
                    .find(|name| sent_mailbox_candidate(name.name(), false))
            })
            .map(|name| name.name().to_owned())
            .ok_or_else(|| Error::Backend {
                backend: "imap-sent-list".into(),
                message: "сервер не объявил папку отправленных (\\Sent)".into(),
            })?;
        if let Some(message_id) = mime_message_id(raw) {
            session
                .select(&sent)
                .await
                .map_err(|error| Error::Backend {
                    backend: "imap-sent-select".into(),
                    message: format!("{sent}: {error}"),
                })?;
            let quoted = message_id.replace('\\', "\\\\").replace('"', "\\\"");
            let existing = session
                .uid_search(format!("HEADER Message-ID \"{quoted}\""))
                .await
                .map_err(|error| Error::Backend {
                    backend: "imap-sent-search".into(),
                    message: format!("{sent}: {error}"),
                })?;
            if !existing.is_empty() {
                tracing::info!(sent, message_id, "серверная Sent-копия уже существует");
                return Ok(None);
            }
        }
        Ok::<_, Error>(Some(sent))
    })
    .await
    .map_err(|_| {
        Error::classified_backend(
            "imap-sent-prepare",
            ErrorKind::Timeout,
            "сервер не ответил при проверке папки Отправленные",
        )
    })??;
    let Some(sent) = ready else {
        return Ok(());
    };
    let confirmed = tokio::time::timeout(
        std::time::Duration::from_secs(60),
        session.append(&sent, Some("(\\Seen)"), None, raw),
    )
    .await
    .map_err(|_| {
        Error::classified_backend(
            "imap-sent-append",
            ErrorKind::Timeout,
            "сервер не подтвердил сохранение копии в Отправленных",
        )
    })?;
    confirmed.map_err(|failure| {
        let error = Error::Backend {
            backend: "imap-sent-append".into(),
            message: format!("{sent}: {failure}"),
        };
        if connection_lost(&error) {
            Error::classified_backend(
                "imap-sent-append",
                ErrorKind::NetworkUnavailable,
                error.to_string(),
            )
        } else {
            error
        }
    })
}

pub(crate) async fn append_oauth_sent(
    host: &str,
    email: &str,
    access_token: &str,
    raw: &[u8],
) -> Result<()> {
    append_sent(
        open_sent_session(connect_oauth(host, email, access_token)).await?,
        raw,
    )
    .await
}

async fn open_sent_session(
    request: impl std::future::Future<Output = Result<OAuthSession>>,
) -> Result<OAuthSession> {
    tokio::time::timeout(std::time::Duration::from_secs(30), request)
        .await
        .map_err(|_| {
            Error::classified_backend(
                "imap-sent-connect",
                ErrorKind::Timeout,
                "сервер не ответил при открытии Отправленных",
            )
        })?
}

pub(crate) async fn append_password_sent(
    host: &str,
    port: u16,
    security: Security,
    username: &str,
    password: &str,
    tls_insecure: bool,
    raw: &[u8],
) -> Result<()> {
    append_sent(
        open_sent_session(connect_password(
            host,
            port,
            security,
            username,
            password,
            tls_insecure,
        ))
        .await?,
        raw,
    )
    .await
}

pub(crate) async fn create_oauth_folder(
    host: &str,
    email: &str,
    access_token: &str,
    parent_path: Option<&str>,
    name: &str,
) -> Result<String> {
    let session = connect_oauth(host, email, access_token).await?;
    create_folder(session, parent_path, name).await
}

pub(crate) async fn create_password_folder(
    host: &str,
    port: u16,
    security: Security,
    username: &str,
    password: &str,
    tls_insecure: bool,
    parent_path: Option<&str>,
    name: &str,
) -> Result<String> {
    let session = connect_password(host, port, security, username, password, tls_insecure).await?;
    create_folder(session, parent_path, name).await
}

/// `parent_path` задаёт родителя, внутри которого создаётся папка (None -
/// верхний уровень). Разделитель иерархии специфичен для сервера (у Яндекса
/// '|', у большинства остальных '/'), поэтому его не угадываем, а спрашиваем
/// у родителя через LIST - так же, как delete_folder ниже узнаёт его перед
/// поиском подпапок.
async fn create_folder(
    mut session: OAuthSession,
    parent_path: Option<&str>,
    name: &str,
) -> Result<String> {
    let parent = parent_path.filter(|path| !path.is_empty());
    let (reported_parent, delimiter) = listed_folder(&mut session, parent.unwrap_or("")).await?;
    let name = validate_folder_name(name, delimiter.as_deref())?;
    let encoded = encode_modified_utf7(name);
    let target = if parent.is_some() {
        let delimiter = delimiter.ok_or_else(|| {
            Error::AccountConfig("сервер не поддерживает подпапки в этой папке".into())
        })?;
        format!("{reported_parent}{delimiter}{encoded}")
    } else {
        encoded
    };
    session
        .create(&target)
        .await
        .map_err(|error| Error::Backend {
            backend: "imap-create".into(),
            message: error.to_string(),
        })?;
    let _ = session.logout().await;
    Ok(target)
}

pub(crate) async fn rename_oauth_folder(
    host: &str,
    email: &str,
    access_token: &str,
    remote_path: &str,
    new_name: &str,
) -> Result<String> {
    let session = connect_oauth(host, email, access_token).await?;
    rename_folder(session, remote_path, new_name).await
}

pub(crate) async fn rename_password_folder(
    host: &str,
    port: u16,
    security: Security,
    username: &str,
    password: &str,
    tls_insecure: bool,
    remote_path: &str,
    new_name: &str,
) -> Result<String> {
    let session = connect_password(host, port, security, username, password, tls_insecure).await?;
    rename_folder(session, remote_path, new_name).await
}

fn validate_folder_name<'a>(name: &'a str, delimiter: Option<&str>) -> Result<&'a str> {
    let trimmed = name.trim();
    if trimmed.is_empty()
        || trimmed.contains(['\0', '\r', '\n'])
        || delimiter.is_some_and(|delimiter| encode_modified_utf7(trimmed).contains(delimiter))
    {
        return Err(Error::AccountConfig(
            "имя папки пустое или содержит разделитель".into(),
        ));
    }
    Ok(trimmed)
}

fn quoted_list_pattern(path: &str) -> Result<String> {
    if path.contains(['\0', '\r', '\n']) {
        return Err(Error::AccountConfig("недопустимое имя папки".into()));
    }
    Ok(format!(
        "\"{}\"",
        path.replace('\\', "\\\\").replace('"', "\\\"")
    ))
}

async fn listed_folder(session: &mut OAuthSession, path: &str) -> Result<(String, Option<String>)> {
    let pattern = (!path.is_empty())
        .then(|| quoted_list_pattern(path))
        .transpose()?;
    let entries = session
        .list(Some(""), pattern.as_deref())
        .await
        .map_err(imap_outbox_error)?
        .try_collect::<Vec<_>>()
        .await
        .map_err(imap_outbox_error)?;
    let entry = entries
        .iter()
        .find(|entry| entry.name() == path)
        .or_else(|| {
            // A single result for an exact, non-wildcard query can report a
            // canonical spelling. Never guess among several matching folders.
            let [entry] = entries.as_slice() else {
                return None;
            };
            (path.is_empty()
                || (!path.contains(['%', '*']) && entry.name().eq_ignore_ascii_case(path)))
            .then_some(entry)
        })
        .ok_or_else(|| Error::AccountConfig("сервер не подтвердил путь папки".into()))?;
    Ok((
        entry.name().to_owned(),
        entry.delimiter().map(str::to_owned),
    ))
}

async fn rename_folder(
    mut session: OAuthSession,
    remote_path: &str,
    new_name: &str,
) -> Result<String> {
    if remote_path.eq_ignore_ascii_case("INBOX") {
        return Err(Error::AccountConfig(
            "системную папку нельзя переименовать".into(),
        ));
    }
    let (remote_path, delimiter) = listed_folder(&mut session, remote_path).await?;
    let delimiter = delimiter.as_deref();
    let name = validate_folder_name(new_name, delimiter)?;
    let prefix_len = delimiter
        .and_then(|delimiter| {
            remote_path
                .rfind(delimiter)
                .map(|index| index + delimiter.len())
        })
        .unwrap_or(0);
    let target = format!(
        "{}{}",
        &remote_path[..prefix_len],
        encode_modified_utf7(name)
    );
    session
        .rename(&remote_path, &target)
        .await
        .map_err(|error| Error::Backend {
            backend: "imap-rename".into(),
            message: error.to_string(),
        })?;
    let _ = session.logout().await;
    Ok(target)
}

pub(crate) async fn delete_oauth_folder(
    host: &str,
    email: &str,
    access_token: &str,
    remote_path: &str,
) -> Result<()> {
    let session = connect_oauth(host, email, access_token).await?;
    delete_folder(session, remote_path).await
}

pub(crate) async fn delete_password_folder(
    host: &str,
    port: u16,
    security: Security,
    username: &str,
    password: &str,
    tls_insecure: bool,
    remote_path: &str,
) -> Result<()> {
    let session = connect_password(host, port, security, username, password, tls_insecure).await?;
    delete_folder(session, remote_path).await
}

async fn delete_folder(mut session: OAuthSession, remote_path: &str) -> Result<()> {
    if remote_path.eq_ignore_ascii_case("INBOX") {
        return Err(Error::AccountConfig(
            "системную папку нельзя удалить".into(),
        ));
    }
    let (remote_path, delimiter) = listed_folder(&mut session, remote_path).await?;
    tracing::info!(remote_path, "imap-delete: запрос удаления папки");

    // Yandex refuses to delete a folder with children. Match the real path
    // prefix because LIST interprets wildcard characters even inside quotes.
    if let Some(delimiter) = delimiter {
        let prefix = format!("{remote_path}{delimiter}");
        let child_pattern = quoted_list_pattern(&format!("{prefix}*"))?;
        let children: Vec<Name> = session
            .list(Some(""), Some(&child_pattern))
            .await
            .map_err(imap_outbox_error)?
            .try_collect()
            .await
            .map_err(imap_outbox_error)?;
        let child_names: Vec<_> = children
            .iter()
            .map(Name::name)
            .filter(|name| name.starts_with(&prefix))
            .collect();
        if !child_names.is_empty() {
            let _ = session.logout().await;
            return Err(Error::AccountConfig(format!(
                "у папки есть вложенные подпапки ({}), сначала удалите или перенесите их: {}",
                child_names.len(),
                child_names.join(", ")
            )));
        }
    }

    // Шаг 3: собственно удаление.
    let result = session.delete(&remote_path).await;
    match &result {
        Ok(()) => tracing::info!(remote_path, "imap-delete: папка удалена"),
        Err(error) => tracing::error!(
            remote_path,
            error = %error,
            "imap-delete: сервер отклонил DELETE"
        ),
    }
    let _ = session.logout().await;
    result.map_err(|error| Error::Backend {
        backend: "imap-delete-folder".into(),
        message: error.to_string(),
    })?;
    Ok(())
}

/// Быстрая проверка токена без скачивания почты.
pub async fn validate_oauth(host: &str, email: &str, access_token: &str) -> Result<()> {
    let mut session = connect_oauth(host, email, access_token).await?;
    validate_session(&mut session).await?;
    let _ = session.logout().await;
    Ok(())
}

pub async fn validate_password(
    host: &str,
    port: u16,
    security: Security,
    username: &str,
    password: &str,
    tls_insecure: bool,
) -> Result<()> {
    let mut session =
        connect_password(host, port, security, username, password, tls_insecure).await?;
    validate_session(&mut session).await?;
    let _ = session.logout().await;
    Ok(())
}

async fn validate_session(session: &mut OAuthSession) -> Result<()> {
    session.noop().await.map_err(|e| Error::Backend {
        backend: "imap-auth".into(),
        message: e.to_string(),
    })?;
    Ok(())
}

pub async fn validate_yandex(email: &str, access_token: &str) -> Result<()> {
    validate_oauth("imap.yandex.com", email, access_token).await
}

pub async fn validate_gmail(email: &str, access_token: &str) -> Result<()> {
    validate_oauth("imap.gmail.com", email, access_token).await
}

/// Применить одну локально поставленную в очередь операцию к IMAP-серверу.
/// Payload содержит полный устойчивый адрес письма: mailbox + UID.
pub async fn apply_oauth_operation(
    host: &str,
    email: &str,
    access_token: &str,
    op_kind: &str,
    payload: &str,
) -> Result<()> {
    let session = connect_oauth(host, email, access_token).await?;
    apply_operation(session, op_kind, payload).await
}

pub async fn apply_password_operation(
    host: &str,
    port: u16,
    security: Security,
    username: &str,
    password: &str,
    tls_insecure: bool,
    op_kind: &str,
    payload: &str,
) -> Result<()> {
    let session = connect_password(host, port, security, username, password, tls_insecure).await?;
    apply_operation(session, op_kind, payload).await
}

/// STORE меняет только те признаки, которые выбраны в операции очереди.
fn imap_store_commands(seen: Option<bool>, flagged: Option<bool>) -> Vec<&'static str> {
    let mut commands = Vec::new();
    if let Some(seen) = seen {
        commands.push(if seen {
            "+FLAGS.SILENT (\\Seen)"
        } else {
            "-FLAGS.SILENT (\\Seen)"
        });
    }
    if let Some(flagged) = flagged {
        commands.push(if flagged {
            "+FLAGS.SILENT (\\Flagged)"
        } else {
            "-FLAGS.SILENT (\\Flagged)"
        });
    }
    commands
}

async fn apply_operation(mut session: OAuthSession, op_kind: &str, payload: &str) -> Result<()> {
    let payload: serde_json::Value = serde_json::from_str(payload)?;
    let folder = payload["folder_path"]
        .as_str()
        .ok_or_else(|| Error::AccountConfig("outbox: нет folder_path".into()))?;
    let uid =
        json_uid(&payload["uid"]).ok_or_else(|| Error::AccountConfig("outbox: нет uid".into()))?;
    let mailbox = session
        .select(folder)
        .await
        .map_err(|error| Error::Backend {
            backend: "imap-outbox".into(),
            message: format!("{folder}: {error}"),
        })?;
    if payload["uidvalidity"].as_u64() == Some(0) {
        return Err(Error::ImapMessageIdentityChanged);
    }
    let expected_uidvalidity = json_uid(&payload["uidvalidity"]);
    verify_message_uid(
        &mut session,
        ImapUid {
            uid,
            uidvalidity: expected_uidvalidity,
            message_id: payload["rfc822_message_id"].as_str(),
        },
        mailbox.uid_validity,
    )
    .await?;
    if expected_uidvalidity.is_some()
        && !session
            .uid_search(format!("UID {uid}"))
            .await
            .map_err(imap_outbox_error)?
            .contains(&uid)
    {
        return Err(Error::ImapMessageIdentityChanged);
    }
    match op_kind {
        "flag" => {
            let changes = super::FlagChanges::from_payload(&payload);
            for command in imap_store_commands(changes.seen, changes.flagged) {
                session
                    .uid_store(uid.to_string(), command)
                    .await
                    .map_err(imap_outbox_error)?
                    .try_collect::<Vec<_>>()
                    .await
                    .map_err(imap_outbox_error)?;
            }
        }
        "move" => {
            let target = payload["target_folder_path"]
                .as_str()
                .ok_or_else(|| Error::AccountConfig("outbox: нет target_folder_path".into()))?;
            let capabilities = session.capabilities().await.map_err(imap_outbox_error)?;
            if capabilities.has_str("MOVE") {
                session
                    .uid_mv(uid.to_string(), target)
                    .await
                    .map_err(imap_outbox_error)?;
            } else {
                require_uid_expunge(&capabilities)?;
                copy_once_then_delete(&mut session, folder, target, uid, mailbox.uid_validity)
                    .await?;
            }
        }
        "delete" => {
            let capabilities = session.capabilities().await.map_err(imap_outbox_error)?;
            require_uid_expunge(&capabilities)?;
            mark_deleted(&mut session, uid).await?;
        }
        other => {
            return Err(Error::AccountConfig(format!(
                "outbox: неизвестная операция {other}"
            )));
        }
    }
    let _ = session.logout().await;
    Ok(())
}

async fn copy_once_then_delete(
    session: &mut OAuthSession,
    source: &str,
    target: &str,
    uid: u32,
    generation: Option<u32>,
) -> Result<()> {
    if source == target
        || (source.eq_ignore_ascii_case("INBOX") && target.eq_ignore_ascii_case("INBOX"))
    {
        return Ok(());
    }
    let original = uid_body(session, uid)
        .await?
        .ok_or(Error::ImapMessageIdentityChanged)?;
    let search = match mime_message_id(&original)
        .filter(|id| !id.bytes().any(|byte| byte.is_ascii_control()))
    {
        Some(id) => {
            let quoted = id.replace('\\', "\\\\").replace('"', "\\\"");
            format!("HEADER Message-ID \"{quoted}\"")
        }
        None => format!(
            "LARGER {} SMALLER {}",
            original.len().saturating_sub(1),
            original.len().saturating_add(1)
        ),
    };
    session.examine(target).await.map_err(imap_outbox_error)?;
    let ids = session
        .uid_search(search)
        .await
        .map_err(imap_outbox_error)?;
    let mut copied = false;
    for candidate in ids {
        if uid_body(session, candidate).await?.as_deref() == Some(original.as_slice()) {
            copied = true;
            break;
        }
    }
    let current = session.select(source).await.map_err(imap_outbox_error)?;
    if generation.is_none()
        || current.uid_validity != generation
        || !session
            .uid_search(format!("UID {uid}"))
            .await
            .map_err(imap_outbox_error)?
            .contains(&uid)
    {
        return Err(Error::ImapMessageIdentityChanged);
    }
    if !copied {
        session
            .uid_copy(uid.to_string(), target)
            .await
            .map_err(imap_outbox_error)?;
    }
    mark_deleted(session, uid).await
}

async fn uid_body(session: &mut OAuthSession, uid: u32) -> Result<Option<Vec<u8>>> {
    let fetched = session
        .uid_fetch(uid.to_string(), "(UID BODY.PEEK[])")
        .await
        .map_err(imap_outbox_error)?
        .try_collect::<Vec<_>>()
        .await
        .map_err(imap_outbox_error)?;
    Ok(fetched
        .iter()
        .find(|message| message.uid == Some(uid))
        .and_then(|message| message.body())
        .map(<[u8]>::to_vec))
}

pub async fn apply_yandex_operation(
    email: &str,
    access_token: &str,
    op_kind: &str,
    payload: &str,
) -> Result<()> {
    apply_oauth_operation("imap.yandex.com", email, access_token, op_kind, payload).await
}

pub async fn apply_gmail_operation(
    email: &str,
    access_token: &str,
    op_kind: &str,
    payload: &str,
) -> Result<()> {
    apply_oauth_operation("imap.gmail.com", email, access_token, op_kind, payload).await
}

fn imap_outbox_error(error: async_imap::error::Error) -> Error {
    Error::Backend {
        backend: "imap-outbox".into(),
        message: error.to_string(),
    }
}

fn require_uid_expunge(capabilities: &async_imap::types::Capabilities) -> Result<()> {
    if capabilities.has_str("UIDPLUS") || capabilities.has_str("IMAP4rev2") {
        Ok(())
    } else {
        Err(Error::PermanentDeleteUnavailable)
    }
}

pub(crate) async fn check_oauth_delete(host: &str, email: &str, token: &str) -> Result<()> {
    check_uid_expunge(connect_oauth(host, email, token).await?).await
}

pub(crate) async fn check_password_delete(
    config: &crate::model::ServerConfig,
    username: &str,
    credential: &str,
) -> Result<()> {
    check_uid_expunge(
        connect_password(
            &config.host,
            config.port,
            config.security,
            username,
            credential,
            config.tls_insecure,
        )
        .await?,
    )
    .await
}

async fn check_uid_expunge(mut session: OAuthSession) -> Result<()> {
    let capabilities = session.capabilities().await.map_err(imap_outbox_error)?;
    let result = require_uid_expunge(&capabilities);
    let _ = session.logout().await;
    result
}

fn json_uid(value: &serde_json::Value) -> Option<u32> {
    value
        .as_u64()
        .and_then(|value| u32::try_from(value).ok())
        .filter(|value| *value != 0)
}

async fn verify_message_uid(
    session: &mut OAuthSession,
    identity: ImapUid<'_>,
    actual: Option<u32>,
) -> Result<()> {
    if identity.uid == 0 || actual.is_none_or(|value| value == 0) {
        return Err(Error::ImapMessageIdentityChanged);
    }
    if let Some(expected) = identity.uidvalidity {
        return (actual == Some(expected))
            .then_some(())
            .ok_or(Error::ImapMessageIdentityChanged);
    }
    // Старые строки могли не знать UIDVALIDITY. Старый UID допускается
    // только если он однозначно найден по Message-ID в выбранной папке.
    let id = identity
        .message_id
        .filter(|id| !id.is_empty() && id.bytes().all(|byte| byte.is_ascii_graphic()))
        .ok_or(Error::ImapMessageIdentityChanged)?;
    let quoted = id.replace('\\', "\\\\").replace('"', "\\\"");
    let found = session
        .uid_search(format!("HEADER Message-ID \"{quoted}\""))
        .await
        .map_err(imap_outbox_error)?;
    if found.len() != 1 || !found.contains(&identity.uid) {
        return Err(Error::ImapMessageIdentityChanged);
    }
    let headers = session
        .uid_fetch(identity.uid.to_string(), "(UID BODY.PEEK[HEADER])")
        .await
        .map_err(imap_outbox_error)?
        .try_collect::<Vec<_>>()
        .await
        .map_err(imap_outbox_error)?;
    let exact = headers
        .iter()
        .find(|fetch| fetch.uid == Some(identity.uid))
        .and_then(|fetch| fetch.header())
        .and_then(|header| mail_parser::MessageParser::default().parse(header))
        .is_some_and(|message| message.message_id() == Some(id));
    exact.then_some(()).ok_or(Error::ImapMessageIdentityChanged)
}

async fn mark_deleted(session: &mut OAuthSession, uid: u32) -> Result<()> {
    session
        .uid_store(uid.to_string(), "+FLAGS.SILENT (\\Deleted)")
        .await
        .map_err(imap_outbox_error)?
        .try_collect::<Vec<_>>()
        .await
        .map_err(imap_outbox_error)?;
    session
        .uid_expunge(uid.to_string())
        .await
        .map_err(imap_outbox_error)?
        .try_collect::<Vec<_>>()
        .await
        .map_err(imap_outbox_error)?;
    Ok(())
}

async fn list_oauth_folders(session: &mut OAuthSession) -> Result<Vec<DiscoveredFolder>> {
    let mut folders = list_oauth_folder_names(session).await?;
    read_folder_counts(session, &mut folders).await?;
    Ok(folders)
}

async fn list_oauth_folder_names(session: &mut OAuthSession) -> Result<Vec<DiscoveredFolder>> {
    let names = session
        .list(Some(""), Some("*"))
        .await
        .map_err(|e| Error::Backend {
            backend: "imap-list".into(),
            message: e.to_string(),
        })?
        .map_ok(|name| {
            let role = if name.name().eq_ignore_ascii_case("INBOX") {
                Some(FolderRole::Inbox)
            } else if name
                .attributes()
                .iter()
                .any(|a| matches!(a, NameAttribute::Sent))
            {
                Some(FolderRole::Sent)
            } else if name
                .attributes()
                .iter()
                .any(|a| matches!(a, NameAttribute::Drafts))
            {
                Some(FolderRole::Drafts)
            } else if name
                .attributes()
                .iter()
                .any(|a| matches!(a, NameAttribute::Junk))
            {
                Some(FolderRole::Spam)
            } else if name
                .attributes()
                .iter()
                .any(|a| matches!(a, NameAttribute::Trash))
            {
                Some(FolderRole::Trash)
            } else if name
                .attributes()
                .iter()
                .any(|a| matches!(a, NameAttribute::Archive | NameAttribute::All))
            {
                Some(FolderRole::Archive)
            } else {
                None
            };
            imap_list_folder(name.name().to_owned(), name.delimiter(), role)
        })
        .try_collect::<Vec<_>>()
        .await
        .map_err(|e| Error::Backend {
            backend: "imap-list".into(),
            message: e.to_string(),
        })?;

    let mut folders = names;
    let explicit_roles: Vec<_> = folders
        .iter()
        .filter(|folder| !folder.role_inferred)
        .filter_map(|folder| folder.role)
        .collect();
    for folder in &mut folders {
        if folder.role_inferred
            && folder
                .role
                .is_some_and(|role| explicit_roles.contains(&role))
        {
            folder.role = None;
            folder.role_inferred = false;
        }
    }
    Ok(folders)
}

async fn read_folder_count<S>(
    session: &mut async_imap::Session<S>,
    folder: &mut DiscoveredFolder,
) -> Result<()>
where
    S: AsyncRead + AsyncWrite + Unpin + std::fmt::Debug + Send,
{
    let status = session
        .status(&folder.remote_path, "(MESSAGES UNSEEN)")
        .await
        .map_err(|error| Error::Backend {
            backend: "imap-status".into(),
            message: format!("{}: {error}", folder_label(&folder.remote_path)),
        })?;
    folder.unread_count = status.unseen.unwrap_or(0) as i64;
    folder.total_count = status.exists as i64;
    folder.counts_known = true;
    Ok(())
}

async fn read_folder_counts(
    session: &mut OAuthSession,
    folders: &mut [DiscoveredFolder],
) -> Result<()> {
    for folder in folders {
        read_folder_count(session, folder).await?;
    }
    Ok(())
}

async fn read_counts_after_manual_fetch<S>(
    session: &mut async_imap::Session<S>,
    folders: &mut [DiscoveredFolder],
    selected: &str,
) where
    S: AsyncRead + AsyncWrite + Unpin + std::fmt::Debug + Send,
{
    let finish = tokio::time::Instant::now() + std::time::Duration::from_secs(8);
    // В первую очередь читаем счётчики папки, выбранной пользователем.
    let index = folders
        .iter()
        .position(|folder| folder.remote_path == selected);
    let order = index
        .into_iter()
        .chain((0..folders.len()).filter(|item| Some(*item) != index));
    for position in order {
        let folder = &mut folders[position];
        let deadline = finish.min(tokio::time::Instant::now() + std::time::Duration::from_secs(2));
        match tokio::time::timeout_at(deadline, read_folder_count(session, folder)).await {
            Ok(Ok(())) => {}
            Ok(Err(error)) => {
                tracing::debug!(
                    error_kind = error.code(),
                    "не удалось обновить счётчики папки IMAP"
                );
                if connection_lost(&error) {
                    break;
                }
            }
            Err(_) => {
                // Ответ остался в сокете. Больше команд на этом соединении не посылаем.
                break;
            }
        }
    }
}

async fn manual_imap_read<T>(
    deadline: Option<tokio::time::Instant>,
    operation: impl std::future::Future<Output = Result<T>>,
) -> Result<T> {
    match deadline {
        Some(deadline) => tokio::time::timeout_at(deadline, operation)
            .await
            .map_err(|_| {
                Error::classified_backend(
                    "imap",
                    ErrorKind::Timeout,
                    "Сервер IMAP не ответил при проверке папки",
                )
            })?,
        None => operation.await,
    }
}

fn imap_list_folder(
    remote_path: String,
    delimiter: Option<&str>,
    role: Option<FolderRole>,
) -> DiscoveredFolder {
    let (parent_remote_path, encoded_name) = delimiter
        .and_then(|delimiter| remote_path.rsplit_once(delimiter))
        .map_or((None, remote_path.as_str()), |(parent, name)| {
            (Some(parent.to_owned()), name)
        });
    let display_name =
        decode_modified_utf7(encoded_name).unwrap_or_else(|| encoded_name.to_owned());
    let explicit_role = role;
    let role = role.or_else(|| {
        if parent_remote_path
            .as_deref()
            .is_none_or(|parent| parent.eq_ignore_ascii_case("INBOX"))
        {
            infer_folder_role("", &display_name)
        } else {
            None
        }
    });
    DiscoveredFolder {
        remote_path,
        display_name,
        role,
        role_inferred: role.is_some() && explicit_role.is_none(),
        counts_known: false,
        parent_remote_path,
        unread_count: 0,
        total_count: 0,
        uidvalidity: None,
        uidnext: None,
        highestmodseq: None,
        sync_token: None,
    }
}

/// Быстро получить папки и счётчики. Используется до тяжёлой загрузки писем.
pub async fn discover_oauth_folders(
    host: &str,
    email: &str,
    access_token: &str,
) -> Result<Vec<DiscoveredFolder>> {
    let mut session = connect_oauth(host, email, access_token).await?;
    let folders = list_oauth_folders(&mut session).await?;
    let _ = session.logout().await;
    Ok(folders)
}

pub async fn discover_password_folders(
    host: &str,
    port: u16,
    security: Security,
    username: &str,
    password: &str,
    tls_insecure: bool,
) -> Result<Vec<DiscoveredFolder>> {
    let mut session =
        connect_password(host, port, security, username, password, tls_insecure).await?;
    let folders = list_oauth_folders(&mut session).await?;
    let _ = session.logout().await;
    Ok(folders)
}

pub async fn discover_yandex_folders(
    email: &str,
    access_token: &str,
) -> Result<Vec<DiscoveredFolder>> {
    discover_oauth_folders("imap.yandex.com", email, access_token).await
}

pub async fn discover_gmail_folders(
    email: &str,
    access_token: &str,
) -> Result<Vec<DiscoveredFolder>> {
    discover_oauth_folders("imap.gmail.com", email, access_token).await
}

async fn fetch_incremental_messages<S: AsyncRead + AsyncWrite + Unpin + std::fmt::Debug + Send>(
    session: &mut async_imap::Session<S>,
    folder: &mut DiscoveredFolder,
    cursor: Option<&FolderSyncCursor>,
    limit: usize,
    retention_days: Option<i64>,
    condstore: bool,
    qresync: bool,
) -> Result<(
    Vec<DiscoveredMessage>,
    Vec<u32>,
    bool,
    bool,
    Vec<DiscoveredFlagUpdate>,
    Vec<u32>,
)> {
    let force_snapshot = cursor.is_some_and(|cursor| cursor.force_imap_snapshot);
    let qresync_selection = if qresync && !force_snapshot {
        if let Some(cursor) = cursor
            && let (Some(uidvalidity), Some(highestmodseq)) =
                (cursor.uidvalidity, cursor.highestmodseq)
            && !cursor.known_uids.is_empty()
        {
            match select_qresync(
                session,
                &folder.remote_path,
                uidvalidity,
                highestmodseq,
                &cursor.known_uids,
            )
            .await
            {
                Ok(selection) => Some(selection),
                Err(error) => {
                    tracing::warn!(folder = %folder.remote_path, %error, "IMAP QRESYNC rejected; falling back to CONDSTORE");
                    None
                }
            }
        } else {
            None
        }
    } else {
        None
    };
    let qresync_used = qresync_selection.is_some();
    let (mailbox, vanished_uids, mut flag_updates) = if let Some(selection) = qresync_selection {
        selection
    } else {
        let mailbox = if condstore {
            session.select_condstore(&folder.remote_path).await
        } else {
            session.select(&folder.remote_path).await
        }
        .map_err(|error| Error::Backend {
            backend: "imap-select".into(),
            message: format!("{}: {error}", folder_label(&folder.remote_path)),
        })?;
        (mailbox, Vec::new(), Vec::new())
    };
    folder.uidvalidity = mailbox.uid_validity;
    folder.uidnext = mailbox.uid_next;
    folder.highestmodseq = mailbox.highest_modseq;
    let uidvalidity_changed = cursor.is_some_and(|cursor| {
        cursor.uidvalidity.is_some()
            && mailbox.uid_validity.is_some()
            && cursor.uidvalidity != mailbox.uid_validity
    });
    let now = chrono::Utc::now().timestamp();
    let last_full_reconcile = cursor
        .and_then(|value| value.sync_token.as_deref())
        .and_then(|value| value.strip_prefix("imap-reconcile:"))
        .and_then(|value| value.parse::<i64>().ok());
    let full_snapshot = force_snapshot
        || cursor.is_none()
        || uidvalidity_changed
        || (mailbox.exists > 0 && cursor.is_some_and(|value| value.last_uid.is_none()))
        || last_full_reconcile.is_none_or(|last| now.saturating_sub(last) >= 24 * 60 * 60);
    let mut uids: Vec<u32> = if full_snapshot {
        session
            .uid_search("ALL")
            .await
            .map_err(|error| Error::Backend {
                backend: "imap-search".into(),
                message: format!("{}: {error}", folder_label(&folder.remote_path)),
            })?
            .into_iter()
            .collect()
    } else if let Some(last_uid) = cursor.and_then(|value| value.last_uid) {
        let first_new = last_uid.saturating_add(1);
        if mailbox
            .uid_next
            .is_some_and(|uid_next| uid_next <= first_new)
        {
            Vec::new()
        } else {
            session
                .uid_search(format!("UID {first_new}:*"))
                .await
                .map_err(|error| Error::Backend {
                    backend: "imap-search".into(),
                    message: format!("{}: {error}", folder_label(&folder.remote_path)),
                })?
                .into_iter()
                .collect()
        }
    } else {
        Vec::new()
    };
    uids.sort_unstable();
    if full_snapshot {
        folder.sync_token = Some(format!("imap-reconcile:{now}"));
    } else {
        folder.sync_token = cursor.and_then(|value| value.sync_token.clone());
    }
    let flag_fetch = if force_snapshot
        && !uidvalidity_changed
        && !uids.is_empty()
        && let Some(last_uid) = cursor.and_then(|value| value.last_uid)
    {
        Some((format!("1:{last_uid}"), "(UID FLAGS)".to_owned()))
    } else if condstore
        && !qresync_used
        && !uidvalidity_changed
        && let Some(previous_modseq) = cursor.and_then(|value| value.highestmodseq)
        && mailbox
            .highest_modseq
            .is_some_and(|current| current > previous_modseq)
    {
        Some((
            "1:*".into(),
            format!("(UID FLAGS MODSEQ) (CHANGEDSINCE {previous_modseq})"),
        ))
    } else {
        None
    };
    if let Some((set, query)) = flag_fetch {
        let fetched = session
            .uid_fetch(set, query)
            .await
            .map_err(|error| Error::Backend {
                backend: "imap-condstore".into(),
                message: format!("{}: {error}", folder_label(&folder.remote_path)),
            })?
            .try_collect::<Vec<_>>()
            .await
            .map_err(|error| Error::Backend {
                backend: "imap-condstore".into(),
                message: format!("{}: {error}", folder_label(&folder.remote_path)),
            })?;
        for fetch in fetched {
            let Some(uid) = fetch.uid else { continue };
            if cursor
                .and_then(|value| value.last_uid)
                .is_some_and(|last_uid| uid > last_uid)
            {
                continue;
            }
            let flags = fetch.flags().collect::<Vec<_>>();
            flag_updates.push(DiscoveredFlagUpdate {
                folder_path: folder.remote_path.clone(),
                uid,
                seen: flags
                    .iter()
                    .any(|flag| matches!(flag, async_imap::types::Flag::Seen)),
                flagged: flags
                    .iter()
                    .any(|flag| matches!(flag, async_imap::types::Flag::Flagged)),
                answered: flags
                    .iter()
                    .any(|flag| matches!(flag, async_imap::types::Flag::Answered)),
                draft: flags
                    .iter()
                    .any(|flag| matches!(flag, async_imap::types::Flag::Draft)),
            });
        }
    }
    let retained_uids = match retention_days {
        Some(days) if days > 0 => {
            let since = (chrono::Utc::now().date_naive() - chrono::Duration::days(days))
                .format("%d-%b-%Y")
                .to_string();
            let mut retained = session
                .uid_search(format!("SINCE {since}"))
                .await
                .map_err(|error| Error::Backend {
                    backend: "imap-search".into(),
                    message: format!("{}: {error}", folder_label(&folder.remote_path)),
                })?
                .into_iter()
                .collect::<Vec<_>>();
            retained.sort_unstable();
            retained
        }
        Some(_) if full_snapshot => uids.clone(),
        Some(_) => Vec::new(),
        None => Vec::new(),
    };
    let selected = if !uidvalidity_changed
        && let Some(cursor) = cursor
        && let Some(last_uid) = cursor.last_uid
    {
        let mut selected = uids
            .iter()
            .copied()
            .filter(|uid| *uid > last_uid)
            .take(limit)
            .collect::<Vec<_>>();
        if retention_days.is_some()
            && let Some(first_uid) = cursor.first_uid
        {
            selected.extend(retained_uids.iter().copied().filter(|uid| *uid < first_uid));
        }
        selected.sort_unstable();
        selected.dedup();
        selected
    } else if retention_days.is_some() {
        retained_uids
    } else {
        uids[uids.len().saturating_sub(limit)..].to_vec()
    };
    if selected.is_empty() {
        return Ok((
            Vec::new(),
            uids,
            uidvalidity_changed,
            full_snapshot,
            flag_updates,
            vanished_uids,
        ));
    }
    let metadata_only = cursor.is_some_and(|cursor| cursor.metadata_only);
    let fetch_items = if metadata_only {
        MESSAGE_PREVIEW_ITEMS
    } else {
        MESSAGE_FETCH_ITEMS
    };
    let mut messages = Vec::with_capacity(selected.len());
    for chunk in selected.chunks(limit.max(1)) {
        let mut pending = chunk
            .iter()
            .copied()
            .collect::<std::collections::HashSet<_>>();
        let set = chunk
            .iter()
            .map(u32::to_string)
            .collect::<Vec<_>>()
            .join(",");
        let fetched = session
            // BODY.PEEK[] принципиален: обычный RFC822/BODY[] устанавливает
            // серверный флаг \\Seen и портит состояние ящика при синхронизации.
            .uid_fetch(set, fetch_items)
            .await
            .map_err(|e| Error::Backend {
                backend: "imap-fetch".into(),
                message: e.to_string(),
            })?
            .try_collect::<Vec<_>>()
            .await
            .map_err(|e| Error::Backend {
                backend: "imap-fetch".into(),
                message: e.to_string(),
            })?;
        for fetch in fetched {
            let Some(uid) = fetch.uid else { continue };
            if !pending.contains(&uid) {
                continue;
            }
            let raw = if metadata_only {
                let Some(header) = fetch.header() else {
                    continue;
                };
                let mut raw = header.to_vec();
                if let Some(preview) = fetch.text() {
                    if !raw.ends_with(b"\r\n\r\n") && !raw.ends_with(b"\n\n") {
                        if !raw.ends_with(b"\n") {
                            raw.extend_from_slice(b"\r\n");
                        }
                        raw.extend_from_slice(b"\r\n");
                    }
                    raw.extend_from_slice(preview);
                }
                raw
            } else {
                let Some(raw) = fetch.body() else {
                    continue;
                };
                raw.to_vec()
            };
            pending.remove(&uid);
            let flags: Vec<_> = fetch.flags().collect();
            messages.push(DiscoveredMessage {
                received_at_ms: fetch.internal_date().map(|date| date.timestamp_millis()),
                folder_path: folder.remote_path.clone(),
                uid,
                uidvalidity: mailbox.uid_validity,
                remote_id: None,
                size: fetch.size,
                seen: flags
                    .iter()
                    .any(|flag| matches!(flag, async_imap::types::Flag::Seen)),
                flagged: flags
                    .iter()
                    .any(|flag| matches!(flag, async_imap::types::Flag::Flagged)),
                answered: flags
                    .iter()
                    .any(|flag| matches!(flag, async_imap::types::Flag::Answered)),
                draft: flags
                    .iter()
                    .any(|flag| matches!(flag, async_imap::types::Flag::Draft)),
                raw,
                body_fetched: !metadata_only,
                has_attachments: None,
            });
        }
        require_missing_uids_vanished(session, pending).await?;
    }
    Ok((
        messages,
        uids,
        uidvalidity_changed,
        full_snapshot,
        flag_updates,
        vanished_uids,
    ))
}

/// Быстрая дозагрузка входящих после IMAP IDLE-события.
pub async fn discover_oauth_inbox(
    host: &str,
    email: &str,
    access_token: &str,
    cursors: &HashMap<String, FolderSyncCursor>,
) -> Result<ImapDiscovery> {
    discover_inbox(
        ImapAuth::OAuth {
            host,
            email,
            access_token,
        },
        cursors,
    )
    .await
}

pub async fn discover_password_inbox(
    host: &str,
    port: u16,
    security: Security,
    username: &str,
    password: &str,
    tls_insecure: bool,
    cursors: &HashMap<String, FolderSyncCursor>,
) -> Result<ImapDiscovery> {
    discover_inbox(
        ImapAuth::Password {
            host,
            port,
            security,
            username,
            password,
            tls_insecure,
        },
        cursors,
    )
    .await
}

async fn discover_inbox(
    auth: ImapAuth<'_>,
    cursors: &HashMap<String, FolderSyncCursor>,
) -> Result<ImapDiscovery> {
    // Этот путь идёт после каждого события IDLE, то есть чаще полной
    // синхронизации: обрывы связи он переживает теми же повторами
    // (imap-reconnect-resilience.md, S-001, S-002).
    let mut reconnects = 0usize;
    let mut session = connect_with_reconnect(&auth, &mut reconnects).await?;
    let mut folders = list_folders_with_reconnect(&auth, &mut session, &mut reconnects).await?;
    let capabilities = session
        .capabilities()
        .await
        .map_err(|error| Error::Backend {
            backend: "imap-capability".into(),
            message: error.to_string(),
        })?;
    let qresync = capabilities.has_str("QRESYNC");
    let condstore = capabilities.has_str("CONDSTORE") || qresync;
    let inbox = folders
        .iter_mut()
        .find(|folder| folder.role == Some(FolderRole::Inbox))
        .ok_or_else(|| Error::Backend {
            backend: "imap-list".into(),
            message: "папка INBOX не найдена".into(),
        })?;
    let path = inbox.remote_path.clone();
    let (messages, uids, reset, full_snapshot, flag_updates, vanished_uids) =
        fetch_folder_with_reconnect(
            &auth,
            &mut session,
            inbox,
            cursors
                .get(&path)
                .or_else(|| cursors.get(super::UNLISTED_FOLDER_CURSOR)),
            None,
            condstore,
            qresync,
            &mut reconnects,
        )
        .await?;
    let _ = session.logout().await;
    Ok(ImapDiscovery {
        folders,
        messages,
        server_remote_ids: Vec::new(),
        server_uids: full_snapshot
            .then_some((path.clone(), uids))
            .into_iter()
            .collect(),
        reset_folders: reset.then_some(path.clone()).into_iter().collect(),
        remote_snapshot: None,
        changed_remote_ids: Vec::new(),
        flag_updates,
        deleted_uids: (!vanished_uids.is_empty())
            .then_some((path, vanished_uids))
            .into_iter()
            .collect(),
        skipped_folders: Vec::new(),
        retain_folder_paths: Vec::new(),
    })
}

pub async fn discover_yandex_inbox(
    email: &str,
    access_token: &str,
    cursors: &HashMap<String, FolderSyncCursor>,
) -> Result<ImapDiscovery> {
    discover_oauth_inbox("imap.yandex.com", email, access_token, cursors).await
}

pub async fn discover_gmail_inbox(
    email: &str,
    access_token: &str,
    cursors: &HashMap<String, FolderSyncCursor>,
) -> Result<ImapDiscovery> {
    discover_oauth_inbox("imap.gmail.com", email, access_token, cursors).await
}

/// Держать отдельное IDLE-соединение до первого изменения INBOX.
pub async fn wait_for_oauth_change(host: &str, email: &str, access_token: &str) -> Result<()> {
    let session = connect_oauth(host, email, access_token).await?;
    wait_for_change(session).await
}

pub async fn wait_for_password_change(
    host: &str,
    port: u16,
    security: Security,
    username: &str,
    password: &str,
    tls_insecure: bool,
) -> Result<()> {
    let session = connect_password(host, port, security, username, password, tls_insecure).await?;
    wait_for_change(session).await
}

async fn wait_for_change(mut session: OAuthSession) -> Result<()> {
    let capabilities = session
        .capabilities()
        .await
        .map_err(|error| Error::Backend {
            backend: "imap-capability".into(),
            message: error.to_string(),
        })?;
    if !capabilities.has_str("IDLE") {
        tokio::time::sleep(std::time::Duration::from_secs(30)).await;
        return Ok(());
    }
    session
        .select("INBOX")
        .await
        .map_err(|error| Error::Backend {
            backend: "imap-select".into(),
            message: error.to_string(),
        })?;
    let next_poll = tokio::time::Instant::now() + std::time::Duration::from_secs(30);
    let mut idle = session.idle();
    if let Err(error) = idle.init().await {
        drop(idle);
        return recover_idle_error(error, next_poll).await;
    }
    let outcome = {
        let (wait, interrupt) = idle.wait();
        // Плановая переустановка IDLE раз в ~90 секунд. Яндекс/промежуточный узел
        // рвут простаивающее соединение уже через ~2 минуты (os error 10054 /
        // peer closed without close_notify). Переустанавливая IDLE проактивно и
        // чаще, чем сервер закрывает, мы держим канал активным и делаем цикл
        // штатным, а не гонкой "ждём, пока оборвут".
        let outcome = tokio::time::timeout(std::time::Duration::from_secs(90), wait).await;
        drop(interrupt);
        outcome
    };
    if let Ok(Err(error)) = outcome {
        drop(idle);
        return recover_idle_error(error, next_poll).await;
    }
    let _ = idle.done().await;
    Ok(())
}

async fn recover_idle_error(
    error: async_imap::error::Error,
    next_poll: tokio::time::Instant,
) -> Result<()> {
    use async_imap::error::Error as ImapError;
    use std::io::ErrorKind as IoErrorKind;

    let disconnected = match &error {
        ImapError::ConnectionLost => true,
        ImapError::Io(error) => matches!(
            error.kind(),
            IoErrorKind::UnexpectedEof
                | IoErrorKind::ConnectionReset
                | IoErrorKind::ConnectionAborted
                | IoErrorKind::BrokenPipe
                | IoErrorKind::NotConnected
        ),
        _ => false,
    };
    if !disconnected {
        return Err(imap_error("imap-idle", error.to_string()));
    }
    // Уже вошли в ящик и открыли INBOX. Оборванное ожидание заменяем
    // обычной проверкой писем. Частые обрывы не ускоряют опрос сервера.
    tracing::debug!("Ожидание новых писем прервано, запланирована проверка почты");
    tokio::time::sleep_until(next_poll).await;
    Ok(())
}

pub async fn wait_for_yandex_change(email: &str, access_token: &str) -> Result<()> {
    wait_for_oauth_change("imap.yandex.com", email, access_token).await
}

pub async fn wait_for_gmail_change(email: &str, access_token: &str) -> Result<()> {
    wait_for_oauth_change("imap.gmail.com", email, access_token).await
}

/// Способ подключения к ящику. Нужен, чтобы после обрыва соединения открыть
/// новое теми же учётными данными (imap-reconnect-resilience.md).
enum ImapAuth<'a> {
    OAuth {
        host: &'a str,
        email: &'a str,
        access_token: &'a str,
    },
    Password {
        host: &'a str,
        port: u16,
        security: Security,
        username: &'a str,
        password: &'a str,
        tls_insecure: bool,
    },
}

impl ImapAuth<'_> {
    async fn connect(&self) -> Result<OAuthSession> {
        match self {
            ImapAuth::OAuth {
                host,
                email,
                access_token,
            } => connect_oauth(host, email, access_token).await,
            ImapAuth::Password {
                host,
                port,
                security,
                username,
                password,
                tls_insecure,
            } => connect_password(host, *port, *security, username, password, *tls_insecure).await,
        }
    }
}

/// Сколько раз повторяем одну операцию после обрыва соединения (S-001, S-002).
const RECONNECT_ATTEMPTS: usize = 2;
/// Предел переподключений на один проход по папкам (S-010).
const RECONNECT_BUDGET: usize = 12;

/// Пауза перед повтором: 1 секунда перед первым, 3 секунды перед вторым (S-003).
fn reconnect_delay(attempt: usize) -> std::time::Duration {
    if attempt <= 1 {
        std::time::Duration::from_secs(1)
    } else {
        std::time::Duration::from_secs(3)
    }
}

/// Обрыв соединения отличается от отказа сервера: после обрыва соединение
/// непригодно и его надо открыть заново, а `NO`/`BAD` приходят по живому
/// соединению и повтора не требуют (S-005). Признак берём из текста ошибки
/// транспорта: async-imap показывает ошибку сокета как `io: ...`, потерю
/// соединения - как `connection lost`. Текст самой ошибки системы локализован,
/// поэтому опираемся только на неизменяемую часть от библиотеки.
fn connection_lost(error: &Error) -> bool {
    let message = match error {
        Error::ClassifiedBackend {
            kind: ErrorKind::NetworkUnavailable,
            ..
        } => return true,
        Error::Backend { message, .. } | Error::ClassifiedBackend { message, .. } => {
            message.to_ascii_lowercase()
        }
        Error::Io(_) => return true,
        _ => return false,
    };
    message.contains("io: ")
        || message.contains("connection lost")
        || message.contains("connection reset")
        || message.contains("broken pipe")
        || message.contains("unexpected end")
}

pub async fn discover_oauth(
    host: &str,
    email: &str,
    access_token: &str,
    cursors: &HashMap<String, FolderSyncCursor>,
    retention_days: i64,
) -> Result<ImapDiscovery> {
    discover_with_auth(
        ImapAuth::OAuth {
            host,
            email,
            access_token,
        },
        cursors,
        retention_days,
    )
    .await
}

pub async fn discover_password(
    host: &str,
    port: u16,
    security: Security,
    username: &str,
    password: &str,
    tls_insecure: bool,
    cursors: &HashMap<String, FolderSyncCursor>,
    retention_days: i64,
) -> Result<ImapDiscovery> {
    discover_with_auth(
        ImapAuth::Password {
            host,
            port,
            security,
            username,
            password,
            tls_insecure,
        },
        cursors,
        retention_days,
    )
    .await
}

/// Открыть соединение, переживая обрыв на самой попытке подключения. Без этого
/// повтора один сорванный `connect` съедал бы попытку целиком, хотя предел
/// переподключений прохода ещё не выбран (S-001, S-010).
async fn connect_with_reconnect(
    auth: &ImapAuth<'_>,
    reconnects: &mut usize,
) -> Result<OAuthSession> {
    let mut attempt = 0usize;
    loop {
        match auth.connect().await {
            Ok(session) => return Ok(session),
            Err(error) => {
                if !connection_lost(&error)
                    || attempt >= RECONNECT_ATTEMPTS
                    || *reconnects >= RECONNECT_BUDGET
                {
                    return Err(error);
                }
                attempt += 1;
                *reconnects += 1;
                tracing::info!(
                    attempt,
                    %error,
                    "IMAP: соединение оборвалось при подключении, пробуем ещё раз"
                );
                tokio::time::sleep(reconnect_delay(attempt)).await;
            }
        }
    }
}

/// Перечислить папки, переоткрывая соединение после обрыва (S-001).
async fn list_folders_with_reconnect(
    auth: &ImapAuth<'_>,
    session: &mut OAuthSession,
    reconnects: &mut usize,
) -> Result<Vec<DiscoveredFolder>> {
    let mut attempt = 0usize;
    loop {
        match list_oauth_folders(session).await {
            Ok(folders) => return Ok(folders),
            Err(error) => {
                if !connection_lost(&error)
                    || attempt >= RECONNECT_ATTEMPTS
                    || *reconnects >= RECONNECT_BUDGET
                {
                    return Err(error);
                }
                attempt += 1;
                *reconnects += 1;
                tracing::info!(
                    attempt,
                    %error,
                    "IMAP: соединение оборвалось на перечислении папок, переподключаемся"
                );
                tokio::time::sleep(reconnect_delay(attempt)).await;
                *session = connect_with_reconnect(auth, reconnects).await?;
            }
        }
    }
}

async fn discover_with_auth(
    auth: ImapAuth<'_>,
    cursors: &HashMap<String, FolderSyncCursor>,
    retention_days: i64,
) -> Result<ImapDiscovery> {
    let mut reconnects = 0usize;
    let selected = cursors
        .iter()
        .find_map(|(path, cursor)| cursor.refresh_selected.then_some(path.as_str()));
    let bounded = selected.is_some()
        || cursors
            .get(super::UNLISTED_FOLDER_CURSOR)
            .is_some_and(|cursor| cursor.bounded_pass);
    let initial_deadline =
        bounded.then(|| tokio::time::Instant::now() + std::time::Duration::from_secs(15));
    let mut session = manual_imap_read(
        initial_deadline,
        connect_with_reconnect(&auth, &mut reconnects),
    )
    .await?;
    let mut folders = if bounded {
        manual_imap_read(initial_deadline, list_oauth_folder_names(&mut session)).await?
    } else {
        list_folders_with_reconnect(&auth, &mut session, &mut reconnects).await?
    };
    let capabilities = manual_imap_read(initial_deadline, async {
        session
            .capabilities()
            .await
            .map_err(|error| Error::Backend {
                backend: "imap-capability".into(),
                message: error.to_string(),
            })
    })
    .await?;
    let qresync = capabilities.has_str("QRESYNC");
    let condstore = qresync || capabilities.has_str("CONDSTORE");
    tracing::debug!(qresync, condstore, "IMAP incremental capabilities");
    let mut messages = Vec::new();
    let mut server_uids = Vec::new();
    let mut reset_folders = Vec::new();
    let mut flag_updates = Vec::new();
    let mut deleted_uids = Vec::new();
    let mut skipped_folders = Vec::new();
    if bounded && selected.is_none() {
        folders.sort_by_key(|folder| {
            let last = cursors
                .get(&folder.remote_path)
                .and_then(|cursor| cursor.sync_token.as_deref())
                .and_then(|token| token.strip_prefix("imap-reconcile:"))
                .and_then(|stamp| stamp.parse::<i64>().ok())
                .unwrap_or_default();
            (last, folder.role != Some(FolderRole::Inbox))
        });
    }
    let deadline =
        bounded.then(|| tokio::time::Instant::now() + std::time::Duration::from_secs(60));
    let mut stopped: Option<Error> = None;
    let mut completed_folders = 0;
    for folder in &mut folders {
        let path = folder.remote_path.clone();
        if selected.is_some_and(|selected| selected != path) {
            continue;
        }
        if let Some(error) = &stopped {
            skipped_folders.push(SkippedFolder {
                name: folder.display_name.clone(),
                kind: error.kind(),
            });
            continue;
        }
        let folder_started = std::time::Instant::now();
        // Чтение папки помечает её курсор (uidvalidity, uidnext, highestmodseq,
        // sync_token) сразу после выбора папки. Если папку дочитать не удалось,
        // курсор должен остаться прежним: иначе следующий проход счёл бы папку
        // уже сверенной и не прочитал бы её ещё сутки.
        let before_read = folder.clone();
        match manual_imap_read(
            deadline,
            fetch_folder_with_reconnect(
                &auth,
                &mut session,
                folder,
                cursors
                    .get(&path)
                    .or_else(|| cursors.get(super::UNLISTED_FOLDER_CURSOR)),
                Some(retention_days),
                condstore,
                qresync,
                &mut reconnects,
            ),
        )
        .await
        {
            Ok((
                mut folder_messages,
                uids,
                reset,
                full_snapshot,
                mut folder_flag_updates,
                vanished,
            )) => {
                completed_folders += 1;
                let messages_count = folder_messages.len();
                let flag_updates_count = folder_flag_updates.len();
                let snapshot_uids_count = if full_snapshot { uids.len() } else { 0 };
                let unchanged =
                    messages_count == 0 && flag_updates_count == 0 && snapshot_uids_count == 0;
                if unchanged {
                    tracing::debug!(
                        collection = %path,
                        scope = if full_snapshot { "full-reconcile" } else { "delta" },
                        messages = messages_count,
                        flag_updates = flag_updates_count,
                        snapshot_uids = snapshot_uids_count,
                        network_ms = folder_started.elapsed().as_millis() as u64,
                        "IMAP collection delta fetched"
                    );
                } else {
                    tracing::info!(
                        collection = %path,
                        scope = if full_snapshot { "full-reconcile" } else { "delta" },
                        messages = messages_count,
                        flag_updates = flag_updates_count,
                        snapshot_uids = snapshot_uids_count,
                        network_ms = folder_started.elapsed().as_millis() as u64,
                        "IMAP collection delta fetched"
                    );
                }
                messages.append(&mut folder_messages);
                flag_updates.append(&mut folder_flag_updates);
                if !vanished.is_empty() {
                    deleted_uids.push((path.clone(), vanished));
                }
                if full_snapshot {
                    server_uids.push((path.clone(), uids));
                }
                if reset {
                    reset_folders.push(path);
                }
            }
            Err(error) if selected.is_some() => return Err(error),
            Err(error) => {
                tracing::warn!(folder = %folder.remote_path, %error, "IMAP: папка пропущена");
                // Возвращаем курсор к состоянию до чтения (S-006): пропущенная
                // папка должна попасть в следующий проход целиком.
                *folder = before_read;
                skipped_folders.push(SkippedFolder {
                    name: folder.display_name.clone(),
                    kind: error.kind(),
                });
                if bounded && (error.kind() == ErrorKind::Timeout || connection_lost(&error)) {
                    // После тайм-аута это соединение больше не используется.
                    // Уже прочитанные папки можно сохранить независимо.
                    stopped = Some(error);
                }
            }
        }
    }
    if completed_folders == 0
        && let Some(error) = stopped.take()
    {
        return Err(error);
    }
    if bounded && stopped.is_none() {
        read_counts_after_manual_fetch(&mut session, &mut folders, selected.unwrap_or("INBOX"))
            .await;
    } else if !bounded {
        let _ = session.logout().await;
    }
    if !skipped_folders.is_empty() {
        tracing::warn!(
            skipped = skipped_folders.len(),
            reconnects,
            "IMAP: проход завершён с пропущенными папками"
        );
    }
    Ok(ImapDiscovery {
        folders,
        messages,
        server_remote_ids: Vec::new(),
        server_uids,
        reset_folders,
        remote_snapshot: None,
        changed_remote_ids: Vec::new(),
        flag_updates,
        deleted_uids,
        skipped_folders,
        retain_folder_paths: Vec::new(),
    })
}

/// Прочитать папку, переоткрывая соединение после обрыва (S-002, S-004, S-009).
/// Отказ сервера по живому соединению возвращается сразу, без повторов (S-005).
#[allow(clippy::too_many_arguments)]
async fn fetch_folder_with_reconnect(
    auth: &ImapAuth<'_>,
    session: &mut OAuthSession,
    folder: &mut DiscoveredFolder,
    cursor: Option<&FolderSyncCursor>,
    retention_days: Option<i64>,
    condstore: bool,
    qresync: bool,
    reconnects: &mut usize,
) -> Result<(
    Vec<DiscoveredMessage>,
    Vec<u32>,
    bool,
    bool,
    Vec<DiscoveredFlagUpdate>,
    Vec<u32>,
)> {
    let mut attempt = 0usize;
    loop {
        match fetch_incremental_messages(
            session,
            folder,
            cursor,
            500,
            retention_days,
            condstore,
            qresync,
        )
        .await
        {
            Ok(result) => return Ok(result),
            Err(error) => {
                if !connection_lost(&error) {
                    return Err(error);
                }
                if attempt >= RECONNECT_ATTEMPTS || *reconnects >= RECONNECT_BUDGET {
                    tracing::warn!(
                        folder = %folder.remote_path,
                        attempts = attempt + 1,
                        %error,
                        "IMAP: повторы после обрыва исчерпаны"
                    );
                    return Err(error);
                }
                attempt += 1;
                *reconnects += 1;
                tracing::info!(
                    folder = %folder.remote_path,
                    attempt,
                    %error,
                    "IMAP: соединение оборвалось, переподключаемся"
                );
                tokio::time::sleep(reconnect_delay(attempt)).await;
                match connect_with_reconnect(auth, reconnects).await {
                    Ok(fresh) => *session = fresh,
                    Err(connect_error) => {
                        tracing::warn!(
                            folder = %folder.remote_path,
                            attempts = attempt,
                            %connect_error,
                            "IMAP: переподключение не удалось"
                        );
                        return Err(connect_error);
                    }
                }
            }
        }
    }
}

pub async fn discover_yandex(
    email: &str,
    access_token: &str,
    cursors: &HashMap<String, FolderSyncCursor>,
    retention_days: i64,
) -> Result<ImapDiscovery> {
    discover_oauth(
        "imap.yandex.com",
        email,
        access_token,
        cursors,
        retention_days,
    )
    .await
}

pub async fn discover_gmail(
    email: &str,
    access_token: &str,
    cursors: &HashMap<String, FolderSyncCursor>,
    retention_days: i64,
) -> Result<ImapDiscovery> {
    discover_oauth(
        "imap.gmail.com",
        email,
        access_token,
        cursors,
        retention_days,
    )
    .await
}

/// Докачать сырой MIME одного письма по UID из конкретной папки. Нужно, когда
/// локальный кэш вычищен по глубине хранения, а пользователь открыл старое письмо.
pub async fn fetch_oauth_message_raw(
    host: &str,
    email: &str,
    access_token: &str,
    folder_path: &str,
    uid: ImapUid<'_>,
) -> Result<Vec<u8>> {
    let session = connect_oauth(host, email, access_token).await?;
    fetch_message_raw(session, folder_path, uid).await
}

#[allow(clippy::too_many_arguments)]
pub async fn fetch_password_message_raw(
    host: &str,
    port: u16,
    security: Security,
    username: &str,
    password: &str,
    tls_insecure: bool,
    folder_path: &str,
    uid: ImapUid<'_>,
) -> Result<Vec<u8>> {
    let session = connect_password(host, port, security, username, password, tls_insecure).await?;
    fetch_message_raw(session, folder_path, uid).await
}

/// Разобрать курсор догрузки: ISO 8601 с временем либо просто дата - тогда
/// границей считаем начало дня.
fn parse_cursor_datetime(before: &str) -> Result<chrono::DateTime<chrono::FixedOffset>> {
    if let Ok(value) = chrono::DateTime::parse_from_rfc3339(before) {
        return Ok(value);
    }
    let invalid = || Error::Backend {
        backend: "imap-older".into(),
        message: format!("некорректная дата {before}"),
    };
    chrono::NaiveDate::parse_from_str(before.get(..10).unwrap_or(before), "%Y-%m-%d")
        .map_err(|_| invalid())?
        .and_hms_opt(0, 0, 0)
        .ok_or_else(invalid)
        .map(|naive| naive.and_utc().fixed_offset())
}

/// Дата из заголовка Date. Курсор догрузки ведётся по дате письма из базы, а
/// там лежит именно заголовок Date - по нему и сверяем границу. Время доставки
/// (INTERNALDATE) для этого не годится: у перенесённого ящика оно у всех писем
/// одинаковое, и страница либо пустела, либо возвращала уже показанное.
fn parse_header_date(header: &[u8]) -> Option<chrono::DateTime<chrono::FixedOffset>> {
    let text = String::from_utf8_lossy(header);
    let mut lines = text.lines();
    let mut value = String::new();
    for line in lines.by_ref() {
        if line.to_ascii_lowercase().starts_with("date:") {
            value.push_str(line.split_once(':')?.1.trim());
            break;
        }
    }
    // Заголовок может быть свёрнут: продолжение начинается с пробела или
    // табуляции, а само значение бывает целиком на строке продолжения.
    for line in lines {
        if !line.starts_with([' ', '\t']) {
            break;
        }
        if !value.is_empty() {
            value.push(' ');
        }
        value.push_str(line.trim());
    }
    chrono::DateTime::parse_from_rfc2822(value.trim()).ok()
}

fn header_date(fetch: &async_imap::types::Fetch) -> Option<chrono::DateTime<chrono::FixedOffset>> {
    parse_header_date(fetch.header()?)
}

async fn fetch_header_dates<S: AsyncRead + AsyncWrite + Unpin + std::fmt::Debug + Send>(
    session: &mut async_imap::Session<S>,
    folder_path: &str,
    uids: &[u32],
    items: &str,
) -> Result<Vec<async_imap::types::Fetch>> {
    let failed = |error: async_imap::error::Error| Error::Backend {
        backend: "imap-older".into(),
        message: format!("{}: {error}", folder_label(folder_path)),
    };
    session
        .uid_fetch(uid_set(uids), items)
        .await
        .map_err(failed)?
        .try_collect::<Vec<_>>()
        .await
        .map_err(failed)
}

/// Отобрать UID писем с датой курсора или старше. SEARCH отбирает по дню, так что
/// письма дня курсора приходят вместе с более новыми - точную границу проверяем
/// по заголовку Date (дешёвый FETCH без тела). Возвращает не больше `limit`
/// самых свежих подходящих после просмотра всех потенциальных кандидатов.
async fn older_than_cursor<S: AsyncRead + AsyncWrite + Unpin + std::fmt::Debug + Send>(
    session: &mut async_imap::Session<S>,
    folder_path: &str,
    uids: &[u32],
    cursor: chrono::DateTime<chrono::FixedOffset>,
    limit: usize,
) -> Result<Vec<(chrono::DateTime<chrono::FixedOffset>, u32)>> {
    if uids.is_empty() {
        return Ok(Vec::new());
    }
    let mut matched = Vec::new();
    // Забираем только заголовок Date - это десятки байт на письмо против
    // килобайтов у полного заголовка. Если сервер ответил без него, повторяем
    // запрос полной секцией: остаться без даты значит потерять границу страницы.
    let mut items = "(UID BODY.PEEK[HEADER.FIELDS (DATE)])";
    for probe in uids.chunks(ARCHIVE_DATE_BATCH) {
        let mut asked = probe
            .iter()
            .copied()
            .collect::<std::collections::HashSet<u32>>();
        let mut fetched = fetch_header_dates(session, folder_path, probe, items).await?;
        // Хватает и одного письма без заголовка: без даты оно уедет в конец
        // очереди и до страницы доберётся только на дне папки, а в базе ляжет с
        // пустой датой и оборвёт курсор догрузки этой папки. Смотрим только на
        // ответы по спрошенным UID - сервер шлёт в тот же поток и незапрошенные
        // FETCH с флагами, у которых заголовка нет по определению.
        if items.contains("HEADER.FIELDS")
            && probe.iter().any(|id| {
                !fetched
                    .iter()
                    .any(|fetch| fetch.uid == Some(*id) && fetch.header().is_some())
            })
        {
            items = "(UID BODY.PEEK[HEADER])";
            fetched = fetch_header_dates(session, folder_path, probe, items).await?;
        }
        matched.extend(fetched.iter().filter_map(|fetch| {
            let uid = fetch.uid?;
            // Сервер шлёт в тот же поток обновления флагов по чужим письмам -
            // берём только то, что сами спрашивали.
            if fetch.header().is_none() || !asked.remove(&uid) {
                return None;
            }
            match header_date(fetch) {
                Some(date) if date > cursor => None,
                Some(date) => Some((date, uid)),
                // Заголовок не прочитался - письмо берём: повторная запись
                // безвредна (save_discovered_messages идемпотентен), потеря
                // письма - нет. Ключом даём начало эпохи, чтобы такие письма
                // уходили в конец очереди и не вытесняли датированные из
                // страницы на каждом заходе.
                None => Some((chrono::DateTime::UNIX_EPOCH.fixed_offset(), uid)),
            }
        }));
        require_missing_uids_vanished(session, asked).await?;
    }
    // Недавно скопированное старое письмо может иметь UID больше всех новых.
    matched.sort_unstable_by(|left, right| left.0.cmp(&right.0).then(left.1.cmp(&right.1)));
    matched.dedup();
    let start = matched.len().saturating_sub(limit);
    matched.drain(..start);
    Ok(matched)
}

/// Догрузить ещё не известные письма, включая письма с датой курсора.
async fn fetch_older_messages<S: AsyncRead + AsyncWrite + Unpin + std::fmt::Debug + Send>(
    mut session: async_imap::Session<S>,
    folder_path: &str,
    before: &str,
    limit: usize,
    known: Option<super::KnownImapMessages<'_>>,
) -> Result<Vec<DiscoveredMessage>> {
    let mailbox = session
        .select(folder_path)
        .await
        .map_err(|error| Error::Backend {
            backend: "imap-select".into(),
            message: format!("{}: {error}", folder_label(folder_path)),
        })?;
    if let Some(expected) = known.and_then(|known| known.uidvalidity)
        && mailbox.uid_validity != Some(expected)
    {
        return Err(Error::ImapMessageIdentityChanged);
    }
    // Курсор приходит с точным временем самого старого показанного письма, а
    // SEARCH сравнивает даты только по дню. Поэтому ищем с запасом - по день
    // курсора включительно, - а точную границу применяем сами по заголовку Date.
    // Иначе письма того же дня, что курсор, но старше его по времени, терялись
    // безвозвратно. SENTBEFORE сравнивает заголовок Date, то есть ту же
    // величину, что и курсор; серверы без него (редкость) обслуживаем через
    // BEFORE по времени доставки.
    let cursor = parse_cursor_datetime(before)?;
    // Запас в двое суток: SEARCH сравнивает дату письма в его собственной зоне, а
    // курсор приходит в UTC. Смещение доходит до +14 часов, поэтому письмо
    // старше курсора может числиться уже следующим днём и в границу "+1 день" не
    // попадало бы.
    let date = (cursor.date_naive() + chrono::Days::new(2))
        .format("%d-%b-%Y")
        .to_string();
    let limit = limit.max(1);
    let mut take = Vec::new();
    for window in [Some(30), Some(180), Some(730), None] {
        let lower = window.and_then(|days| {
            cursor
                .date_naive()
                .checked_sub_days(chrono::Days::new(days))
        });
        let lower_clause = lower.map_or_else(String::new, |day| {
            format!(" SENTSINCE {}", day.format("%d-%b-%Y"))
        });
        let (found, bounded) = match session
            .uid_search(format!("SENTBEFORE {date}{lower_clause}"))
            .await
        {
            Ok(found) => (found, lower.is_some()),
            Err(_) if lower.is_some() => continue,
            Err(_) => (
                session
                    .uid_search(format!("BEFORE {date}"))
                    .await
                    .map_err(|error| Error::Backend {
                        backend: "imap-search".into(),
                        message: format!("{}: {error}", folder_label(folder_path)),
                    })?,
                false,
            ),
        };
        let mut uids = found
            .into_iter()
            .filter(|uid| known.is_none_or(|known| !known.uids.contains(uid)))
            .collect::<Vec<_>>();
        uids.sort_unstable();
        let page = older_than_cursor(&mut session, folder_path, &uids, cursor, limit).await?;
        // SEARCH использует календарную дату письма. Оставляем запас на
        // часовые пояса, чтобы нижнее окно не исключило письмо с той же датой.
        let covered = lower
            .and_then(|day| day.checked_add_days(chrono::Days::new(2)))
            .is_some_and(|earliest| {
                page.len() == limit
                    && page.first().is_some_and(|(date, _)| {
                        date.with_timezone(&chrono::Utc).date_naive() >= earliest
                    })
            });
        if !bounded || covered {
            take.extend(page.into_iter().map(|(_, id)| id));
            break;
        }
    }
    if take.is_empty() {
        let _ = session.logout().await;
        return Ok(Vec::new());
    }
    let set = uid_set(&take);
    let fetched = session
        .uid_fetch(set, MESSAGE_FETCH_ITEMS)
        .await
        .map_err(|error| Error::Backend {
            backend: "imap-fetch".into(),
            message: error.to_string(),
        })?
        .try_collect::<Vec<_>>()
        .await
        .map_err(|error| Error::Backend {
            backend: "imap-fetch".into(),
            message: error.to_string(),
        })?;
    let mut messages = Vec::new();
    let mut pending = take.into_iter().collect::<std::collections::HashSet<_>>();
    for fetch in fetched {
        let Some(uid) = fetch.uid else { continue };
        let Some(raw) = fetch.body() else { continue };
        if !pending.remove(&uid) {
            continue;
        }
        let flags: Vec<_> = fetch.flags().collect();
        messages.push(DiscoveredMessage {
            received_at_ms: None,
            folder_path: folder_path.to_owned(),
            uid,
            uidvalidity: mailbox.uid_validity,
            remote_id: None,
            size: fetch.size,
            seen: flags
                .iter()
                .any(|flag| matches!(flag, async_imap::types::Flag::Seen)),
            flagged: flags
                .iter()
                .any(|flag| matches!(flag, async_imap::types::Flag::Flagged)),
            answered: flags
                .iter()
                .any(|flag| matches!(flag, async_imap::types::Flag::Answered)),
            draft: flags
                .iter()
                .any(|flag| matches!(flag, async_imap::types::Flag::Draft)),
            raw: raw.to_vec(),
            body_fetched: true,
            has_attachments: None,
        });
    }
    require_missing_uids_vanished(&mut session, pending).await?;
    let _ = session.logout().await;
    if messages.is_empty() {
        return Err(Error::Backend {
            backend: "imap-fetch".into(),
            message: "Страница архива изменилась во время загрузки. Повторите догрузку.".into(),
        });
    }
    Ok(messages)
}

/// Догрузка при прокрутке с повторами после обрыва связи: пользователь ждёт
/// письма прямо сейчас, поэтому один разрыв не должен оставлять список пустым
/// (imap-reconnect-resilience.md, S-002, S-003).
async fn fetch_older_with_reconnect(
    auth: ImapAuth<'_>,
    folder_path: &str,
    before: &str,
    limit: usize,
    known: Option<super::KnownImapMessages<'_>>,
) -> Result<Vec<DiscoveredMessage>> {
    let mut reconnects = 0usize;
    let mut attempt = 0usize;
    loop {
        let session = connect_with_reconnect(&auth, &mut reconnects).await?;
        match fetch_older_messages(session, folder_path, before, limit, known).await {
            Ok(messages) => return Ok(messages),
            Err(error) => {
                if !connection_lost(&error)
                    || attempt >= RECONNECT_ATTEMPTS
                    || reconnects >= RECONNECT_BUDGET
                {
                    return Err(error);
                }
                attempt += 1;
                reconnects += 1;
                tracing::info!(
                    folder = %folder_path,
                    attempt,
                    %error,
                    "IMAP: догрузка оборвалась, переподключаемся"
                );
                tokio::time::sleep(reconnect_delay(attempt)).await;
            }
        }
    }
}

pub async fn fetch_older_oauth(
    host: &str,
    email: &str,
    access_token: &str,
    folder_path: &str,
    before: &str,
    limit: usize,
    known: Option<super::KnownImapMessages<'_>>,
) -> Result<Vec<DiscoveredMessage>> {
    fetch_older_with_reconnect(
        ImapAuth::OAuth {
            host,
            email,
            access_token,
        },
        folder_path,
        before,
        limit,
        known,
    )
    .await
}

pub async fn fetch_older_password(
    host: &str,
    port: u16,
    security: Security,
    username: &str,
    password: &str,
    tls_insecure: bool,
    folder_path: &str,
    before: &str,
    limit: usize,
    known: Option<super::KnownImapMessages<'_>>,
) -> Result<Vec<DiscoveredMessage>> {
    fetch_older_with_reconnect(
        ImapAuth::Password {
            host,
            port,
            security,
            username,
            password,
            tls_insecure,
        },
        folder_path,
        before,
        limit,
        known,
    )
    .await
}

async fn fetch_message_raw(
    mut session: OAuthSession,
    folder_path: &str,
    identity: ImapUid<'_>,
) -> Result<Vec<u8>> {
    let mailbox = session
        .select(folder_path)
        .await
        .map_err(|error| Error::Backend {
            backend: "imap-select".into(),
            message: format!("{}: {error}", folder_label(folder_path)),
        })?;
    verify_message_uid(&mut session, identity, mailbox.uid_validity).await?;
    let uid = identity.uid;
    let fetched = session
        .uid_fetch(uid.to_string(), "(UID BODY.PEEK[])")
        .await
        .map_err(|error| Error::Backend {
            backend: "imap-fetch".into(),
            message: error.to_string(),
        })?
        .try_collect::<Vec<_>>()
        .await
        .map_err(|error| Error::Backend {
            backend: "imap-fetch".into(),
            message: error.to_string(),
        })?;
    let raw = fetched
        .iter()
        .find(|fetch| fetch.uid == Some(uid))
        .and_then(|fetch| fetch.body())
        .map(<[u8]>::to_vec);
    let _ = session.logout().await;
    raw.ok_or_else(|| Error::Backend {
        backend: "imap-fetch".into(),
        message: format!("письмо uid={uid} не найдено на сервере"),
    })
}

/// IMAP использует modified UTF-7 для имён папок (RFC 3501, раздел 5.1.3).
/// Декодер оставлен локальным, чтобы не тащить устаревшую кодировочную библиотеку.
/// Читаемое имя папки для сообщений об ошибке. IMAP отдаёт пути в
/// модифицированном UTF-7 ("&BCEEPwQwBDw-" вместо "Спам"), и без декодирования
/// пользователь видит в тексте ошибки набор служебных символов.
fn folder_label(path: &str) -> String {
    let decoded = decode_modified_utf7(path).unwrap_or_else(|| path.to_owned());
    format!("папка \"{decoded}\"")
}

fn decode_modified_utf7(value: &str) -> Option<String> {
    use base64::Engine;
    let mut out = String::new();
    let mut rest = value;
    while let Some(start) = rest.find('&') {
        out.push_str(&rest[..start]);
        rest = &rest[start + 1..];
        let end = rest.find('-')?;
        let encoded = &rest[..end];
        if encoded.is_empty() {
            out.push('&');
        } else {
            let standard = encoded.replace(',', "/");
            let padded = format!("{standard}{}", "=".repeat((4 - standard.len() % 4) % 4));
            let bytes = base64::engine::general_purpose::STANDARD
                .decode(padded)
                .ok()?;
            if bytes.len() % 2 != 0 {
                return None;
            }
            let units = bytes
                .as_chunks::<2>()
                .0
                .iter()
                .map(|pair| u16::from_be_bytes(*pair));
            out.extend(
                char::decode_utf16(units).map(|ch| ch.unwrap_or(char::REPLACEMENT_CHARACTER)),
            );
        }
        rest = &rest[end + 1..];
    }
    out.push_str(rest);
    Some(out)
}

fn encode_modified_utf7(value: &str) -> String {
    use base64::Engine;
    let mut output = String::new();
    let mut encoded = Vec::new();
    let flush = |output: &mut String, encoded: &mut Vec<u8>| {
        if encoded.is_empty() {
            return;
        }
        let value = base64::engine::general_purpose::STANDARD_NO_PAD
            .encode(&*encoded)
            .replace('/', ",");
        output.push('&');
        output.push_str(&value);
        output.push('-');
        encoded.clear();
    };
    for ch in value.chars() {
        if (' '..='~').contains(&ch) && ch != '&' {
            flush(&mut output, &mut encoded);
            output.push(ch);
        } else if ch == '&' {
            flush(&mut output, &mut encoded);
            output.push_str("&-");
        } else {
            for unit in ch.encode_utf16(&mut [0_u16; 2]).iter() {
                encoded.extend_from_slice(&unit.to_be_bytes());
            }
        }
    }
    flush(&mut output, &mut encoded);
    output
}

#[cfg(test)]
mod manual_refresh_tests {
    use super::*;
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

    #[tokio::test]
    async fn manual_folder_deadline_keeps_timeout_as_the_cause() {
        let error = manual_imap_read(
            Some(tokio::time::Instant::now()),
            std::future::pending::<Result<()>>(),
        )
        .await
        .unwrap_err();
        assert_eq!(error.kind(), ErrorKind::Timeout);
        let disconnected =
            Error::classified_backend("imap", ErrorKind::NetworkUnavailable, "Соединение прервано");
        let error = manual_imap_read(None, async { Err::<(), _>(disconnected) })
            .await
            .unwrap_err();
        assert_eq!(error.kind(), ErrorKind::NetworkUnavailable);
    }

    #[tokio::test]
    async fn archive_scroll_reads_every_message_with_the_same_date_once() {
        use std::collections::HashSet;

        let date = "Date: Tue, 8 Dec 2026 10:00:00 +0000\r\n\r\n";
        let mut known = HashSet::from([5]);
        for expected in [2, 2, 0] {
            let (client, server) = tokio::io::duplex(8192);
            let server = tokio::spawn(async move {
                let (read, mut write) = tokio::io::split(server);
                let mut lines = BufReader::new(read).lines();
                write.write_all(b"* OK Test IMAP\r\n").await.unwrap();
                while let Some(line) = lines.next_line().await.unwrap() {
                    let (tag, command) = line.split_once(' ').unwrap();
                    let response = match command {
                        command if command.starts_with("LOGIN ") => String::new(),
                        "SELECT \"Archive\"" => {
                            "* 5 EXISTS\r\n* OK [UIDVALIDITY 7] Valid\r\n".to_owned()
                        }
                        command if command.starts_with("UID SEARCH SENTBEFORE ") => {
                            "* SEARCH 1 2 3 4 5\r\n".to_owned()
                        }
                        command if command.starts_with("UID FETCH ") => {
                            let (uids, items) = command
                                .trim_start_matches("UID FETCH ")
                                .split_once(' ')
                                .unwrap();
                            let mut response = String::new();
                            for range in uids.split(',') {
                                let (start, end) = range.split_once(':').unwrap_or((range, range));
                                for uid in
                                    start.parse::<u32>().unwrap()..=end.parse::<u32>().unwrap()
                                {
                                    let section = if items.contains("HEADER.FIELDS") {
                                        "BODY[HEADER.FIELDS (DATE)]"
                                    } else {
                                        "BODY[]"
                                    };
                                    response.push_str(&format!("* {uid} FETCH (UID {uid} FLAGS () {section} {{{}}}\r\n{date})\r\n", date.len()));
                                }
                            }
                            response
                        }
                        "LOGOUT" => "* BYE Done\r\n".to_owned(),
                        _ => panic!("Неожиданная команда IMAP {command}"),
                    };
                    write
                        .write_all(format!("{response}{tag} OK Done\r\n").as_bytes())
                        .await
                        .unwrap();
                    if command == "LOGOUT" {
                        break;
                    }
                }
            });
            let mut client = async_imap::Client::new(client);
            client.read_response().await.unwrap();
            let session = client.login("owner", "test").await.unwrap();
            let page = fetch_older_messages(
                session,
                "Archive",
                "2026-12-08T10:00:00Z",
                2,
                Some(super::super::KnownImapMessages {
                    uidvalidity: Some(7),
                    uids: &known,
                }),
            )
            .await
            .unwrap();
            assert_eq!(page.len(), expected);
            for message in page {
                assert!(known.insert(message.uid));
            }
            server.await.unwrap();
        }
        assert_eq!(known.len(), 5);
    }

    #[tokio::test]
    async fn a_sent_copy_losing_its_append_confirmation_is_uncertain() {
        use tokio::io::AsyncReadExt as _;
        let (client, server) = tokio::io::duplex(4096);
        let raw = b"Subject: sent copy\r\n\r\nbody";
        let server = tokio::spawn(async move {
            let (read, mut write) = tokio::io::split(server);
            let mut reader = BufReader::new(read);
            write.write_all(b"* OK Test IMAP\r\n").await.unwrap();
            loop {
                let mut line = String::new();
                if reader.read_line(&mut line).await.unwrap() == 0 {
                    return;
                }
                let (tag, command) = line.trim_end().split_once(' ').unwrap();
                if command.starts_with("APPEND ") {
                    write.write_all(b"+ Send literal\r\n").await.unwrap();
                    let mut received = vec![0; raw.len()];
                    reader.read_exact(&mut received).await.unwrap();
                    assert_eq!(&received, raw);
                    return;
                }
                let data = if command.starts_with("LIST ") {
                    "* LIST (\\Sent) \"/\" \"Sent\"\r\n"
                } else {
                    ""
                };
                write
                    .write_all(format!("{data}{tag} OK Done\r\n").as_bytes())
                    .await
                    .unwrap();
            }
        });
        let mut client = async_imap::Client::new(client);
        client.read_response().await.unwrap();
        let session = client.login("me", "test").await.unwrap();
        let error = append_sent(session, raw).await.unwrap_err();
        assert_eq!(error.backend(), Some("imap-sent-append"));
        assert_eq!(error.kind(), ErrorKind::NetworkUnavailable);
        server.await.unwrap();
    }

    #[tokio::test]
    async fn manual_fetch_survives_a_rejected_status_and_preserves_old_counts() {
        let (client, server) = tokio::io::duplex(4096);
        let server = tokio::spawn(async move {
            let (read, mut write) = tokio::io::split(server);
            let mut lines = BufReader::new(read).lines();
            write.write_all(b"* OK Test IMAP\r\n").await.unwrap();
            while let Some(line) = lines.next_line().await.unwrap() {
                let (tag, command) = line.split_once(' ').unwrap();
                let response = match command {
                    command if command.starts_with("LOGIN ") => format!("{tag} OK Done\r\n"),
                    "SELECT \"Archive\"" => format!(
                        "* 1 EXISTS\r\n* OK [UIDVALIDITY 7] Valid\r\n* OK [UIDNEXT 8] Next\r\n{tag} OK Done\r\n"
                    ),
                    "UID SEARCH ALL" => format!("* SEARCH 7\r\n{tag} OK Done\r\n"),
                    command if command.starts_with("UID FETCH 7 ") => {
                        let raw = "Subject: selected message\r\n\r\nbody";
                        format!(
                            "* 1 FETCH (UID 7 FLAGS () BODY[] {{{}}}\r\n{raw})\r\n{tag} OK Done\r\n",
                            raw.len()
                        )
                    }
                    "STATUS \"Archive\" (MESSAGES UNSEEN)" => {
                        format!("* STATUS \"Archive\" (MESSAGES 1 UNSEEN 1)\r\n{tag} OK Done\r\n")
                    }
                    "STATUS \"Other\" (MESSAGES UNSEEN)" => {
                        format!("{tag} NO Status unavailable\r\n")
                    }
                    _ => panic!("Unexpected IMAP command: {command}"),
                };
                write.write_all(response.as_bytes()).await.unwrap();
            }
        });
        let mut client = async_imap::Client::new(client);
        client.read_response().await.unwrap();
        let mut session = client.login("me", "test").await.unwrap();
        let mut folders = vec![
            imap_list_folder("Other".into(), None, None),
            imap_list_folder("Archive".into(), None, None),
        ];
        let (messages, _, _, _, _, _) = fetch_incremental_messages(
            &mut session,
            &mut folders[1],
            None,
            10,
            Some(0),
            false,
            false,
        )
        .await
        .unwrap();
        read_counts_after_manual_fetch(&mut session, &mut folders, "Archive").await;
        assert_eq!(messages.len(), 1);
        assert!(!folders[0].counts_known);
        assert!(folders[1].counts_known);
        assert_eq!(folders[1].unread_count, 1);
        drop(session);
        server.await.unwrap();

        let db = crate::storage::repo::test_storage::open_test_db("imap-partial-status").await;
        let account: i64 = sqlx::query_scalar("INSERT INTO accounts(uuid,email,provider,backend_kind,auth_kind) VALUES('manual-status','test@example.test','generic','imap','password') RETURNING id")
            .fetch_one(&db.write_pool).await.unwrap();
        sqlx::query("INSERT INTO folders(account_id,remote_path,display_name,unread_count,total_count) VALUES(?,'Other','Other',8,12)")
            .bind(account).execute(&db.write_pool).await.unwrap();
        db.save_discovered_folders(account, &folders).await.unwrap();
        db.save_discovered_messages(account, &messages, false)
            .await
            .unwrap();
        let counts: (i64, i64) = sqlx::query_as("SELECT unread_count,total_count FROM folders WHERE account_id=? AND remote_path='Other'").bind(account).fetch_one(&db.pool).await.unwrap();
        assert_eq!(counts, (8, 12));
        let subject: String = sqlx::query_scalar("SELECT subject FROM messages WHERE account_id=?")
            .bind(account)
            .fetch_one(&db.pool)
            .await
            .unwrap();
        assert_eq!(subject, "selected message");
        db.close().await;
    }

    #[tokio::test]
    async fn manual_refresh_reads_current_uids_and_flags_on_basic_imap() {
        let (client, server) = tokio::io::duplex(4096);
        let server = tokio::spawn(async move {
            let (read, mut write) = tokio::io::split(server);
            let mut lines = BufReader::new(read).lines();
            write.write_all(b"* OK Test IMAP\r\n").await.unwrap();
            while let Some(line) = lines.next_line().await.unwrap() {
                let (tag, command) = line.split_once(' ').unwrap();
                let response = match command {
                    command if command.starts_with("LOGIN ") => "",
                    "SELECT \"Archive\"" => {
                        "* 1 EXISTS\r\n* OK [UIDVALIDITY 7] Valid\r\n* OK [UIDNEXT 4] Next\r\n"
                    }
                    "UID SEARCH ALL" => "* SEARCH 2\r\n",
                    "UID FETCH 1:3 (UID FLAGS)" => "* 1 FETCH (UID 2 FLAGS (\\Seen))\r\n",
                    _ => panic!("Unexpected IMAP command: {command}"),
                };
                let response = format!("{response}{tag} OK Done\r\n");
                write.write_all(response.as_bytes()).await.unwrap();
            }
        });
        let mut client = async_imap::Client::new(client);
        client.read_response().await.unwrap();
        let mut session = client.login("me", "test").await.unwrap();
        let mut folder = imap_list_folder("Archive".into(), None, None);
        let mut cursor = FolderSyncCursor {
            uidvalidity: Some(7),
            first_uid: Some(2),
            last_uid: Some(3),
            known_uids: vec![2, 3],
            sync_token: Some(format!("imap-reconcile:{}", chrono::Utc::now().timestamp())),
            ..Default::default()
        };
        let (_, uids, _, full, flags, _) = fetch_incremental_messages(
            &mut session,
            &mut folder,
            Some(&cursor),
            100,
            Some(0),
            false,
            false,
        )
        .await
        .unwrap();
        assert!(!full && uids.is_empty() && flags.is_empty());

        cursor.force_imap_snapshot = true;
        let (_, uids, _, full, flags, _) = fetch_incremental_messages(
            &mut session,
            &mut folder,
            Some(&cursor),
            100,
            Some(0),
            false,
            false,
        )
        .await
        .unwrap();
        assert!(full);
        assert_eq!(uids, [2]);
        assert_eq!(flags.len(), 1);
        assert_eq!(flags[0].uid, 2);
        assert!(flags[0].seen);
        drop(session);
        server.await.unwrap();
    }
}

#[cfg(test)]
mod utf7_tests {
    use super::{
        FolderRole, MESSAGE_FETCH_ITEMS, decode_modified_utf7, encode_modified_utf7, folder_label,
        imap_list_folder, imap_store_commands, mime_message_id, parse_cursor_datetime,
        parse_header_date, sent_mailbox_candidate, uid_set, validate_folder_name,
    };

    #[test]
    fn imap_list_decodes_yandex_names_and_keeps_encoded_parent_paths() {
        let trash = encode_modified_utf7("Удаленные");
        let parent = imap_list_folder(trash.clone(), Some("|"), None);
        assert_eq!(parent.display_name, "Удаленные");
        assert_eq!(parent.role, Some(FolderRole::Trash));
        assert_eq!(parent.parent_remote_path, None);

        let pending = imap_list_folder(format!("{trash}|pending"), Some("|"), None);
        assert_eq!(pending.parent_remote_path.as_deref(), Some(trash.as_str()));
        assert_eq!(pending.display_name, "pending");

        let encoded_drafts = encode_modified_utf7("Черновики");
        let path = format!("{trash}|pending|{encoded_drafts}");
        let child = imap_list_folder(path.clone(), Some("|"), None);
        assert_eq!(child.remote_path, path);
        assert_eq!(
            child.parent_remote_path.as_deref(),
            Some(pending.remote_path.as_str())
        );
        assert_eq!(child.display_name, "Черновики");
        assert_eq!(child.role, None);
        let special_use = imap_list_folder(path, Some("|"), Some(FolderRole::Drafts));
        assert_eq!(special_use.role, Some(FolderRole::Drafts));
    }

    #[test]
    fn imap_list_splits_only_on_the_server_delimiter() {
        let child = imap_list_folder("Work.2026/Archive|old".into(), Some("."), None);
        assert_eq!(child.parent_remote_path.as_deref(), Some("Work"));
        assert_eq!(child.display_name, "2026/Archive|old");

        for delimiter in [None, Some("|")] {
            let folder = imap_list_folder("Work/Trash".into(), delimiter, None);
            assert_eq!(folder.display_name, "Work/Trash");
            assert_eq!(folder.parent_remote_path, None);
            assert_eq!(folder.role, None);
        }
    }

    #[test]
    fn imap_list_infers_nested_roles_only_directly_under_inbox() {
        for (path, role) in [
            ("INBOX.Trash", Some(FolderRole::Trash)),
            ("inbox.Trash", Some(FolderRole::Trash)),
            ("Work.Trash", None),
        ] {
            assert_eq!(imap_list_folder(path.into(), Some("."), None).role, role);
        }
    }

    #[test]
    fn qresync_known_uids_are_compacted_without_inventing_gaps() {
        assert_eq!(uid_set(&[9, 2, 3, 4, 9, 12, 13]), "2:4,9,12:13");
    }

    #[test]
    fn header_date_is_read_from_full_header_section() {
        // Граница догрузки считается по этой дате: не разберём заголовок -
        // страница поедет и письма начнут теряться.
        let header = b"Received: from mx.example.test\r\nDate: Mon, 20 Jul 2026 10:30:00 +0300\r\nSubject: Demo\r\n\r\n";
        let parsed = parse_header_date(header).expect("date header");
        assert_eq!(parsed.to_utc().to_rfc3339(), "2026-07-20T07:30:00+00:00");

        // Свёрнутый заголовок: продолжение с отступа.
        let folded = b"Date: Mon, 20 Jul 2026\r\n 10:30:00 +0300\r\nSubject: Demo\r\n\r\n";
        assert_eq!(
            parse_header_date(folded).expect("folded date").to_utc(),
            parsed.to_utc()
        );

        assert!(parse_header_date(b"Subject: no date here\r\n\r\n").is_none());
    }

    #[test]
    fn backfill_cursor_accepts_iso_and_plain_dates() {
        assert_eq!(
            parse_cursor_datetime("2026-07-20T10:30:00+03:00")
                .expect("iso cursor")
                .to_utc()
                .to_rfc3339(),
            "2026-07-20T07:30:00+00:00"
        );
        assert_eq!(
            parse_cursor_datetime("2026-07-20")
                .expect("plain cursor")
                .to_utc()
                .to_rfc3339(),
            "2026-07-20T00:00:00+00:00"
        );
        assert!(parse_cursor_datetime("вчера").is_err());
    }

    #[test]
    fn message_fetch_never_marks_mail_as_seen() {
        assert!(MESSAGE_FETCH_ITEMS.contains("BODY.PEEK[]"));
        assert!(!MESSAGE_FETCH_ITEMS.contains(" RFC822 "));
    }

    #[test]
    fn flag_commands_set_seen_and_flagged_independently() {
        assert_eq!(
            imap_store_commands(Some(true), None),
            vec!["+FLAGS.SILENT (\\Seen)"]
        );
        assert_eq!(
            imap_store_commands(Some(false), None),
            vec!["-FLAGS.SILENT (\\Seen)"]
        );
        assert_eq!(
            imap_store_commands(Some(true), Some(true)),
            vec!["+FLAGS.SILENT (\\Seen)", "+FLAGS.SILENT (\\Flagged)"]
        );
        assert_eq!(
            imap_store_commands(Some(false), Some(true)),
            vec!["-FLAGS.SILENT (\\Seen)", "+FLAGS.SILENT (\\Flagged)"]
        );
        assert_eq!(
            imap_store_commands(Some(true), Some(false)),
            vec!["+FLAGS.SILENT (\\Seen)", "-FLAGS.SILENT (\\Flagged)"]
        );
        // Отсутствие "flagged" в payload (старые операции из outbox) не должно
        // порождать команду по \Flagged вовсе.
        assert_eq!(imap_store_commands(Some(true), None).len(), 1);
        assert_eq!(
            imap_store_commands(None, Some(true)),
            vec!["+FLAGS.SILENT (\\Flagged)"]
        );
    }

    #[test]
    fn decodes_imap_folder_names() {
        assert_eq!(decode_modified_utf7("INBOX").as_deref(), Some("INBOX"));
        assert_eq!(
            decode_modified_utf7("&BB4EQgQ,BEAEMAQyBDsENQQ9BD0ESwQ1-").as_deref(),
            Some("Отправленные")
        );
        assert_eq!(decode_modified_utf7("A&-B").as_deref(), Some("A&B"));
    }

    #[test]
    fn folder_label_is_readable_in_error_text() {
        // Пользователь видел "&BCEEPwQwBDw-" вместо имени папки: путь IMAP
        // подставлялся в текст ошибки как есть.
        assert_eq!(folder_label("&BCEEPwQwBDw-"), "папка \"Спам\"");
        assert_eq!(folder_label("INBOX"), "папка \"INBOX\"");
        // Нераспознанный путь показываем как есть, а не теряем.
        assert_eq!(folder_label("&broken"), "папка \"&broken\"");
    }

    #[test]
    fn encodes_imap_folder_names() {
        let encoded = encode_modified_utf7("Архив & old");
        assert_eq!(
            decode_modified_utf7(&encoded).as_deref(),
            Some("Архив & old")
        );
    }

    #[test]
    fn encodes_cyrillic_folder_name_for_create() {
        // CREATE отправляет имя в modified UTF-7 (RFC 3501) - проверяем, что
        // кириллица кодируется в ASCII (сырые байты запрещены в mailbox name)
        // и обратно декодируется без потерь.
        let encoded = encode_modified_utf7("Заметки");
        assert!(encoded.is_ascii());
        assert_ne!(encoded, "Заметки");
        assert_eq!(decode_modified_utf7(&encoded).as_deref(), Some("Заметки"));
    }

    #[test]
    fn validate_folder_name_rejects_empty_and_separators() {
        assert!(validate_folder_name("   ", None).is_err());
        assert!(validate_folder_name("a/b", Some("/")).is_err());
        assert!(validate_folder_name("a|b", Some("|")).is_err());
        assert!(validate_folder_name("a.b", Some(".")).is_err());
        assert!(validate_folder_name("a/b|c", Some(".")).is_ok());
        assert_eq!(
            validate_folder_name("  Заметки  ", Some(".")).unwrap(),
            "Заметки"
        );
    }

    #[test]
    fn recognizes_sent_mailbox_by_special_use_or_localized_name() {
        assert!(sent_mailbox_candidate("anything", true));
        assert!(sent_mailbox_candidate("Sent Items", false));
        assert!(sent_mailbox_candidate(
            "&BB4EQgQ,BEAEMAQyBDsENQQ9BD0ESwQ1-",
            false
        ));
        assert!(!sent_mailbox_candidate("INBOX", false));
    }

    #[test]
    fn extracts_message_id_for_idempotent_sent_append() {
        let raw =
            b"From: me@example.test\r\nMessage-ID: <stable@example.test>\r\nSubject: x\r\n\r\nbody";
        assert_eq!(
            mime_message_id(raw).as_deref(),
            Some("<stable@example.test>")
        );
        assert_eq!(mime_message_id(b"Subject: none\r\n\r\nbody"), None);
    }
}

#[cfg(test)]
mod reconnect_tests {
    //! Проверки устойчивости к обрыву соединения (imap-reconnect-resilience.md).
    use super::{
        Error, ErrorKind, RECONNECT_ATTEMPTS, RECONNECT_BUDGET, connection_lost, imap_error,
        reconnect_delay, recover_idle_error, transport_error_kind,
    };

    fn backend_error(message: &str) -> Error {
        Error::Backend {
            backend: "imap-select".into(),
            message: message.into(),
        }
    }

    #[test]
    fn socket_errors_are_treated_as_a_lost_connection() {
        // S-002: именно так выглядит разрыв со стороны сервера в журнале.
        assert!(connection_lost(&backend_error(
            "папка \"INBOX\": io: Удаленный хост принудительно разорвал существующее подключение. (os error 10054)"
        )));
        assert!(connection_lost(&backend_error("connection lost")));
        assert!(connection_lost(&backend_error("io: Broken pipe")));
        assert!(connection_lost(&Error::Io(std::io::Error::new(
            std::io::ErrorKind::ConnectionReset,
            "reset"
        ))));
    }

    #[test]
    fn server_refusals_do_not_trigger_a_reconnect() {
        // S-005: ответ по живому соединению повторять незачем.
        assert!(!connection_lost(&backend_error(
            "папка \"INBOX\": no: Mailbox doesn't exist"
        )));
        assert!(!connection_lost(&backend_error(
            "папка \"INBOX\": bad: Invalid command"
        )));
        assert!(!connection_lost(&Error::Other("прочее".into())));
    }

    #[tokio::test]
    async fn idle_disconnect_schedules_a_poll_but_refusals_remain_errors() {
        use async_imap::error::Error as ImapError;
        use std::io::{Error as IoError, ErrorKind as IoErrorKind};

        let next_poll = tokio::time::Instant::now();
        let interrupted = ImapError::Io(IoError::new(
            IoErrorKind::UnexpectedEof,
            "peer closed connection without sending TLS close_notify",
        ));
        assert!(recover_idle_error(interrupted, next_poll).await.is_ok());
        assert!(
            recover_idle_error(ImapError::ConnectionLost, next_poll)
                .await
                .is_ok()
        );

        let refusal = ImapError::No("IDLE is not allowed".into());
        assert!(recover_idle_error(refusal, next_poll).await.is_err());
        let invalid = ImapError::Io(IoError::new(IoErrorKind::InvalidData, "invalid TLS data"));
        assert!(recover_idle_error(invalid, next_poll).await.is_err());
    }

    #[test]
    fn imap_text_classification_stays_inside_the_core() {
        assert_eq!(
            imap_error("imap-auth", "NO [AUTHENTICATIONFAILED] invalid".into()).code(),
            "invalid_credentials"
        );
        assert_eq!(
            imap_error("imap-select", "io: connection reset".into()).code(),
            "network_unavailable"
        );
        assert_eq!(
            imap_error("imap-select", "NO mailbox missing".into()).code(),
            "unknown"
        );
    }

    /// Отказ рукопожатия называется по своей настоящей причине (#115).
    ///
    /// Сервер закрывает соединение на шаге TLS, и до этой правки такой отказ
    /// звался ошибкой сертификата: человеку показывали "не удалось проверить
    /// сертификат сервера", а настоящая причина оставалась в подробностях.
    /// Ошибка самого сертификата при этом должна остаться собой - иначе
    /// просроченный сертификат выглядел бы обрывом связи.
    #[test]
    fn a_broken_handshake_is_named_by_its_real_cause() {
        let cases = [
            (
                "Удаленный хост принудительно разорвал существующее подключение. (os error 10054)",
                Some(ErrorKind::NetworkUnavailable),
            ),
            (
                "connection reset by peer",
                Some(ErrorKind::NetworkUnavailable),
            ),
            ("unexpected eof", Some(ErrorKind::NetworkUnavailable)),
            ("operation timed out", Some(ErrorKind::Timeout)),
            // Настоящая беда с сертификатом текстом не опознаётся, и шаг
            // рукопожатия остаётся при своём виде ошибки.
            ("invalid peer certificate: Expired", None),
            ("certificate verify failed", None),
        ];
        for (message, expected) in cases {
            assert_eq!(
                transport_error_kind(&message.to_ascii_lowercase()),
                expected,
                "текст: {message}"
            );
        }
    }

    #[test]
    fn retry_pauses_grow_from_one_second_to_three() {
        // S-003.
        assert_eq!(reconnect_delay(1).as_secs(), 1);
        assert_eq!(reconnect_delay(2).as_secs(), 3);
    }

    #[test]
    fn retry_limits_keep_a_pass_bounded() {
        // S-001, S-002, S-010: повторов на операцию и переподключений за проход.
        assert_eq!(RECONNECT_ATTEMPTS, 2);
        assert_eq!(RECONNECT_BUDGET, 12);
    }
}
