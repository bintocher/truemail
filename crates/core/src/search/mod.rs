//! Полнотекстовый поиск по нормализованным словам в базе Turso.
//! Тот же индекс доступен внешнему API как источник поиска.

use crate::Result;
use crate::storage::Db;
use sqlx::QueryBuilder;
use sqlx_turso_core::Turso;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::sync::{Semaphore, watch};
use unicode_normalization::UnicodeNormalization;

const INDEX_BATCH: i64 = 64;
const UNINDEXED_SEARCH_LIMIT: i64 = 16;
const FALLBACK_BUDGET: Duration = Duration::from_millis(25);

pub(crate) struct SearchWork {
    refresh: Mutex<RefreshState>,
    background: Arc<Semaphore>,
    interactive: Arc<Semaphore>,
    revision: watch::Sender<u64>,
}

impl Default for SearchWork {
    fn default() -> Self {
        Self {
            refresh: Mutex::default(),
            background: Arc::new(Semaphore::new(1)),
            interactive: Arc::new(Semaphore::new(2)),
            revision: watch::channel(0).0,
        }
    }
}

#[derive(Default)]
enum RefreshState {
    #[default]
    Idle,
    Running,
    Repeat,
}

impl SearchWork {
    fn request_refresh(&self) -> bool {
        let mut state = self.refresh.lock().expect("search refresh state poisoned");
        match *state {
            RefreshState::Idle => {
                *state = RefreshState::Running;
                true
            }
            RefreshState::Running | RefreshState::Repeat => {
                *state = RefreshState::Repeat;
                false
            }
        }
    }

    fn finish_refresh(&self) -> bool {
        let mut state = self.refresh.lock().expect("search refresh state poisoned");
        if matches!(*state, RefreshState::Repeat) {
            *state = RefreshState::Running;
            true
        } else {
            *state = RefreshState::Idle;
            false
        }
    }
}

#[derive(Debug, Default)]
pub struct SearchResult {
    pub ids: Vec<i64>,
    /// Письма в очереди индексации ещё могут дополнить эту выдачу.
    pub incomplete: bool,
}

#[async_trait::async_trait]
pub trait SearchIndex: Send + Sync {
    /// Проиндексировать тело письма (метаданные индексируются триггером БД).
    async fn index_body(&self, message_id: i64, body_text: &str) -> Result<()>;
    /// Полнотекстовый поиск, вернуть id писем.
    async fn search(&self, query: &str, limit: i64) -> Result<Vec<i64>>;
    async fn search_with_status(&self, query: &str, limit: i64) -> Result<SearchResult> {
        Ok(SearchResult {
            ids: self.search(query, limit).await?,
            incomplete: false,
        })
    }
}

/// Индекс по началу слова хранится вместе с письмами в зашифрованной Turso.
#[derive(Clone)]
pub struct TursoSearch {
    db: Db,
}

impl TursoSearch {
    pub fn new(db: Db) -> Self {
        Self { db }
    }

    /// Последний готовый индекс доступен подписчику сразу после подключения.
    pub fn index_updates(db: &Db) -> watch::Receiver<u64> {
        db.search_work.revision.subscribe()
    }
}

#[async_trait::async_trait]
impl SearchIndex for TursoSearch {
    async fn index_body(&self, message_id: i64, body_text: &str) -> Result<()> {
        sqlx::query("UPDATE message_search SET body = ? WHERE rowid = ?")
            .bind(body_text)
            .bind(message_id)
            .execute(&self.db.write_pool)
            .await?;
        Ok(())
    }

    async fn search(&self, query: &str, limit: i64) -> Result<Vec<i64>> {
        Ok(self.search_inner(query, limit, false).await?.ids)
    }

    async fn search_with_status(&self, query: &str, limit: i64) -> Result<SearchResult> {
        self.search_inner(query, limit, true).await
    }
}

impl TursoSearch {
    async fn search_inner(
        &self,
        query: &str,
        limit: i64,
        report_status: bool,
    ) -> Result<SearchResult> {
        let phrases = query_phrases(query);
        if phrases.is_empty() || limit <= 0 {
            return Ok(SearchResult::default());
        }

        let mut reader = self.db.pool.begin().await?;
        let mut sql = QueryBuilder::<Turso>::new("WITH matched AS (");
        for (index, phrase) in phrases.iter().enumerate() {
            if index != 0 {
                sql.push(" UNION ALL ");
            }
            sql.push(
                "SELECT term_start.message_id, max(term_start.weight) AS score
                      FROM message_search_terms term_start WHERE term_start.token",
            );
            token_condition(
                &mut sql,
                "term_start.token",
                &phrase.tokens[0],
                phrase.prefix && phrase.tokens.len() == 1,
            );
            for (position, token) in phrase.tokens.iter().enumerate().skip(1) {
                sql.push(" AND EXISTS(SELECT 1 FROM message_search_terms term_at
                          WHERE term_at.message_id=term_start.message_id AND term_at.weight=term_start.weight
                            AND term_at.position=term_start.position+")
                    .push_bind(position as i64)
                    .push(" AND term_at.token");
                token_condition(
                    &mut sql,
                    "term_at.token",
                    token,
                    phrase.prefix && position + 1 == phrase.tokens.len(),
                );
                sql.push(")");
            }
            sql.push(" GROUP BY term_start.message_id");
        }
        sql.push(
            ") SELECT sum(matched.score), matched.message_id FROM matched JOIN message_search s
            ON s.message_id=matched.message_id WHERE s.dirty=0
            GROUP BY matched.message_id HAVING count(*) = ",
        )
        .push_bind(phrases.len() as i64)
        .push(" ORDER BY sum(matched.score) DESC, matched.message_id DESC LIMIT ")
        .push_bind(limit);
        let mut hits: Vec<(i64, i64)> = sql.build_query_as().fetch_all(&mut *reader).await?;
        let incomplete = if report_status {
            sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM message_search WHERE dirty=1)")
                .fetch_one(&mut *reader)
                .await?
        } else {
            false
        };
        if hits.len() >= limit as usize {
            reader.commit().await?;
        } else {
            let recent = self.search_recent(reader, phrases);
            let matches = if hits.is_empty() {
                recent.await?
            } else {
                // Готовые совпадения не ждут даже отдельную очередь поиска.
                tokio::time::timeout(FALLBACK_BUDGET, recent)
                    .await
                    .unwrap_or_else(|_| Ok(Vec::new()))?
            };
            hits.extend(matches);
            hits.sort_unstable_by(|a, b| b.cmp(a));
        }
        self.schedule_refresh();
        Ok(SearchResult {
            ids: hits
                .into_iter()
                .take(limit as usize)
                .map(|(_, id)| id)
                .collect(),
            incomplete,
        })
    }

    async fn search_recent(
        &self,
        mut reader: sqlx::Transaction<'static, Turso>,
        phrases: Vec<Phrase>,
    ) -> Result<Vec<(i64, i64)>> {
        let Ok(slot) = self.db.search_work.interactive.clone().try_acquire_owned() else {
            reader.commit().await?;
            return Ok(Vec::new());
        };
        // Недавно сохранённые письма можно найти до построения индекса. Запрос
        // не захватывает писателя и не читает весь архив необработанного текста.
        let recent: Vec<SearchDocument> = sqlx::query_as(
            "SELECT message_id,revision,subject,from_text,to_text,substr(body,1,32768) AS body
             FROM message_search WHERE dirty=1 ORDER BY message_id DESC LIMIT ?",
        )
        .bind(UNINDEXED_SEARCH_LIMIT)
        .fetch_all(&mut *reader)
        .await?;
        reader.commit().await?;
        if recent.is_empty() {
            return Ok(Vec::new());
        }
        tokio::task::spawn_blocking(move || {
            let _slot = slot;
            recent
                .iter()
                .filter_map(|doc| {
                    let fields = doc.fields().map(|(text, weight)| (words(text), weight));
                    let score: Option<i64> = phrases
                        .iter()
                        .map(|phrase| {
                            fields
                                .iter()
                                .filter(|(tokens, _)| phrase.matches(tokens))
                                .map(|(_, weight)| *weight)
                                .max()
                        })
                        .sum();
                    score.map(|score| (score, doc.message_id))
                })
                .collect()
        })
        .await
        .map_err(|error| crate::Error::Other(error.to_string()))
    }

    /// Продолжить индексирование в фоне без ожидания поискового запроса.
    pub fn schedule_refresh(&self) {
        if !self.db.search_work.request_refresh() {
            return;
        }
        let index = self.clone();
        tokio::spawn(async move {
            loop {
                if let Err(error) = index.refresh_dirty().await {
                    tracing::warn!(error_kind = error.code(), "индексирование писем отложено");
                }
                if !index.db.search_work.finish_refresh() {
                    break;
                }
            }
        });
    }

    /// Полностью построить индекс, например, до публикации перенесённой базы.
    pub async fn refresh_dirty(&self) -> Result<()> {
        let mut updated = false;
        loop {
            let batch: Vec<SearchDocument> = sqlx::query_as(
                "SELECT message_id,revision,subject,from_text,to_text,body FROM message_search
                 WHERE dirty=1 ORDER BY message_id LIMIT ?",
            )
            .bind(INDEX_BATCH)
            .fetch_all(&self.db.pool)
            .await?;
            if batch.is_empty() {
                if updated {
                    self.db.search_work.revision.send_modify(|revision| {
                        *revision = revision.wrapping_add(1);
                    });
                }
                return Ok(());
            }
            let slot = self
                .db
                .search_work
                .background
                .clone()
                .acquire_owned()
                .await
                .expect("the background search queue stays open");
            let documents = tokio::task::spawn_blocking(move || {
                let _slot = slot;
                batch
                    .into_iter()
                    .map(|doc| {
                        let terms =
                            doc.fields()
                                .into_iter()
                                .flat_map(|(text, weight)| {
                                    words(text).into_iter().enumerate().map(
                                        move |(position, token)| (weight, position as i64, token),
                                    )
                                })
                                .collect::<Vec<_>>();
                        (doc.message_id, doc.revision, terms)
                    })
                    .collect::<Vec<_>>()
            })
            .await
            .map_err(|error| crate::Error::Other(error.to_string()))?;

            let mut tx = self.db.begin_write().await?;
            for (id, revision, terms) in documents {
                let claimed = sqlx::query(
                    "UPDATE message_search SET dirty=0
                                             WHERE message_id=? AND revision=? AND dirty=1",
                )
                .bind(id)
                .bind(revision)
                .execute(&mut *tx)
                .await?;
                if claimed.rows_affected() == 0 {
                    continue;
                }
                updated = true;
                sqlx::query("DELETE FROM message_search_terms WHERE message_id=?")
                    .bind(id)
                    .execute(&mut *tx)
                    .await?;
                for slice in terms.chunks(256) {
                    let mut sql = QueryBuilder::<Turso>::new(
                        "INSERT INTO message_search_terms(message_id,weight,position,token) ",
                    );
                    sql.push_values(slice, |mut row, (weight, position, token)| {
                        row.push_bind(id)
                            .push_bind(*weight)
                            .push_bind(*position)
                            .push_bind(token);
                    });
                    sql.build().execute(&mut *tx).await?;
                }
            }
            tx.commit().await?;
            tokio::task::yield_now().await;
        }
    }
}

#[derive(sqlx::FromRow)]
struct SearchDocument {
    message_id: i64,
    revision: i64,
    subject: String,
    from_text: String,
    to_text: String,
    body: String,
}

impl SearchDocument {
    fn fields(&self) -> [(&str, i64); 4] {
        [
            (&self.body, 1),
            (&self.to_text, 2),
            (&self.from_text, 3),
            (&self.subject, 4),
        ]
    }
}

#[derive(Debug, PartialEq, Eq)]
struct Phrase {
    tokens: Vec<String>,
    prefix: bool,
}

impl Phrase {
    fn matches(&self, document_tokens: &[String]) -> bool {
        let Some((last, leading)) = self.tokens.split_last() else {
            return false;
        };
        document_tokens.windows(self.tokens.len()).any(|window| {
            let (candidate, before) = window.split_last().expect("nonempty phrase");
            before == leading
                && if self.prefix {
                    candidate.starts_with(last)
                } else {
                    candidate == last
                }
        })
    }
}

fn token_condition(sql: &mut QueryBuilder<Turso>, column: &'static str, token: &str, prefix: bool) {
    if prefix {
        sql.push(" >= ")
            .push_bind(token)
            .push(" AND ")
            .push(column)
            .push(" < ")
            .push_bind(format!("{token}\u{10ffff}"));
    } else {
        sql.push(" = ").push_bind(token);
    }
}

fn query_phrases(query: &str) -> Vec<Phrase> {
    let mut phrases = Vec::new();
    let mut chars = query.chars().peekable();
    while let Some(first) = chars.next() {
        if first.is_whitespace() {
            continue;
        }
        let mut text = String::new();
        let prefix = if first == '"' {
            while let Some(ch) = chars.next() {
                if ch == '"' && chars.next_if_eq(&'"').is_none() {
                    break;
                }
                text.push(ch);
            }
            chars.next_if_eq(&'*').is_some()
        } else {
            text.push(first);
            while let Some(ch) = chars.next_if(|ch| !ch.is_whitespace() && *ch != '"') {
                text.push(ch);
            }
            if text == "AND" {
                continue;
            }
            let prefix = text.ends_with('*');
            if prefix {
                text.pop();
            }
            prefix
        };
        let tokens = words(&text);
        if !tokens.is_empty() {
            phrases.push(Phrase { tokens, prefix });
        }
    }
    phrases
}

fn words(text: &str) -> Vec<String> {
    let mut tokens = Vec::new();
    let mut token = String::new();
    for ch in text.chars() {
        if ch.is_alphanumeric()
            || matches!(u32::from(ch), 0xE000..=0xF8FF | 0xF0000..=0xFFFFD | 0x100000..=0x10FFFD)
        {
            let mut canonical = std::iter::once(ch).nfd();
            let base = canonical.next().unwrap_or(ch);
            if base.is_ascii_alphabetic() && canonical.all(unicode61_diacritic) {
                token.push(base.to_ascii_lowercase());
            } else {
                token.extend(ch.to_lowercase());
            }
        } else if !unicode61_diacritic(ch) && !token.is_empty() {
            tokens.push(std::mem::take(&mut token));
        }
    }
    if !token.is_empty() {
        tokens.push(token);
    }
    tokens
}

// SQLite unicode61 ignores these combining marks inside a word. Precomposed
// non-Latin letters, including Cyrillic й and ё, keep their original identity.
fn unicode61_diacritic(ch: char) -> bool {
    match u32::from(ch) {
        code @ 0x300..=0x31f => (0x0802_9fdf_u32 & (1 << (code - 0x300))) != 0,
        code @ 0x320..=0x331 => (0x0003_61f8_u32 & (1 << (code - 0x320))) != 0,
        _ => false,
    }
}

/// Раскладко-независимое сопоставление запроса (латиница <-> кириллица по позициям
/// клавиш): "as" находит "фы", "ыуе" находит "set". Используется в «Поиске и командах».
pub fn layout_variants(q: &str) -> Vec<String> {
    const RU: &str = "йцукенгшщзхъфывапролджэячсмитьбю";
    const EN: &str = "qwertyuiop[]asdfghjkl;'zxcvbnm,.";
    let conv = |s: &str, from: &str, to: &str| -> String {
        let to: Vec<char> = to.chars().collect();
        s.chars()
            .map(|c| match from.chars().position(|f| f == c) {
                Some(i) if i < to.len() => to[i],
                _ => c,
            })
            .collect()
    };
    let ql = q.to_lowercase();
    vec![ql.clone(), conv(&ql, RU, EN), conv(&ql, EN, RU)]
}

/// Безопасное представление префиксного запроса. Благодаря `*` поиск начинает находить
/// слова уже с двух введённых символов (`дро` -> `Дром`, `ошь` -> `Jimny`
/// после преобразования раскладки). Кавычки исключают влияние операторов,
/// введённых пользователем.
pub fn prefix_query(q: &str) -> Option<String> {
    let tokens = q
        .split_whitespace()
        .filter(|token| token.chars().count() >= 2)
        .map(|token| format!("\"{}\"*", token.replace('"', "\"\"")))
        .collect::<Vec<_>>();
    (!tokens.is_empty()).then(|| tokens.join(" AND "))
}

/// Префиксные варианты с коррекцией одной лишней/ошибочной клавиши для одного
/// слова длиной от четырёх символов. Например, `jimy` дополнительно проверяет
/// `jim*` и поэтому находит `Jimny`, не расширяя шумные двухбуквенные запросы.
pub fn typo_prefix_queries(q: &str) -> Vec<String> {
    let mut queries = prefix_query(q).into_iter().collect::<Vec<_>>();
    let tokens = q.split_whitespace().collect::<Vec<_>>();
    if tokens.len() != 1 || tokens[0].chars().count() < 4 {
        return queries;
    }
    let chars = tokens[0].chars().collect::<Vec<_>>();
    for skipped in 0..chars.len() {
        let candidate = chars
            .iter()
            .enumerate()
            .filter_map(|(index, ch)| (index != skipped).then_some(*ch))
            .collect::<String>();
        if let Some(query) = prefix_query(&candidate)
            && !queries.contains(&query)
        {
            queries.push(query);
        }
    }
    queries
}

#[cfg(test)]
mod tests {
    use super::{
        SearchIndex, SearchWork, TursoSearch, layout_variants, prefix_query, typo_prefix_queries,
        words,
    };
    use crate::storage::{Db, repo::test_storage::open_test_db};

    #[test]
    fn builds_safe_prefix_query_from_two_characters() {
        assert_eq!(prefix_query("др"), Some("\"др\"*".into()));
        assert_eq!(
            prefix_query("Дро Suzuki"),
            Some("\"Дро\"* AND \"Suzuki\"*".into())
        );
        assert_eq!(prefix_query("д"), None);
    }

    #[test]
    fn converts_physical_keyboard_layout() {
        assert!(layout_variants("ошь").contains(&"jim".to_owned()));
    }

    #[test]
    fn tolerates_one_wrong_key_in_longer_single_word() {
        assert!(typo_prefix_queries("jimy").contains(&"\"jim\"*".to_owned()));
        assert_eq!(typo_prefix_queries("др"), vec!["\"др\"*"]);
    }

    #[test]
    fn preserves_refresh_requested_after_a_worker_reads_the_last_empty_batch() {
        let work = SearchWork::default();
        assert!(work.request_refresh());

        // A save requests refresh after the worker sees an empty queue, but
        // before it gives up ownership. Multiple saves need just one more pass.
        assert!(!work.request_refresh());
        assert!(!work.request_refresh());
        assert!(work.finish_refresh());
        assert!(!work.finish_refresh());

        assert!(work.request_refresh());
        assert!(!work.finish_refresh());
    }

    async fn search_folder(db: &Db) -> i64 {
        let account: i64 = sqlx::query_scalar(
            "INSERT INTO accounts(uuid,email,provider,backend_kind,auth_kind)
             VALUES('search-test','search@example.test','generic','imap','password') RETURNING id",
        )
        .fetch_one(&db.write_pool)
        .await
        .unwrap();
        sqlx::query_scalar(
            "INSERT INTO folders(account_id,remote_path,display_name)
             VALUES(?,'INBOX','Inbox') RETURNING id",
        )
        .bind(account)
        .fetch_one(&db.write_pool)
        .await
        .unwrap()
    }

    async fn search_message(db: &Db, folder: i64, uid: i64, subject: &str, from: &str) -> i64 {
        sqlx::query_scalar(
            "INSERT INTO messages(account_id,folder_id,uid,subject,from_addr)
             SELECT account_id,id,?,?,? FROM folders WHERE id=? RETURNING id",
        )
        .bind(uid)
        .bind(subject)
        .bind(from)
        .bind(folder)
        .fetch_one(&db.write_pool)
        .await
        .unwrap()
    }

    #[test]
    fn folds_latin_diacritics_and_keeps_cyrillic_letters() {
        assert_eq!(
            words("Café Cafe\u{301} Ộ Ёж Йод"),
            ["cafe", "cafe", "o", "ёж", "йод"]
        );
    }

    #[tokio::test]
    async fn searches_diacritics_and_ordered_phrases_with_a_prefix_on_the_last_word() {
        let db = open_test_db("search-phrases").await;
        let folder = search_folder(&db).await;
        let correct =
            search_message(&db, folder, 1, "Café annual reporting", "alice@example.com").await;
        search_message(
            &db,
            folder,
            2,
            "Example company annualized reporting",
            "alicex@elsewhere.test",
        )
        .await;
        search_message(
            &db,
            folder,
            3,
            "Reporting reports annual",
            "com@example.alice",
        )
        .await;
        search_message(&db, folder, 4, "Annual", "reporting@elsewhere.test").await;
        let index = TursoSearch::new((*db).clone());
        // The small dirty set is searchable while the background index catches up.
        let address = prefix_query("alice@example.co").unwrap();
        assert_eq!(index.search(&address, 10).await.unwrap(), [correct]);
        index.refresh_dirty().await.unwrap();
        for query in [address.as_str(), "\"annual report\"*", "cafe"] {
            assert_eq!(index.search(query, 10).await.unwrap(), [correct], "{query}");
        }
        assert!(
            index
                .search("\"annual report\"", 10)
                .await
                .unwrap()
                .is_empty()
        );
        db.close().await;
    }

    #[tokio::test]
    async fn returns_indexed_results_without_waiting_for_the_writer() {
        let db = open_test_db("search-available").await;
        let folder = search_folder(&db).await;
        let indexed = search_message(&db, folder, 1, "Уже готово", "").await;
        let index = TursoSearch::new((*db).clone());
        index.refresh_dirty().await.unwrap();
        let mut updates = TursoSearch::index_updates(&db);
        let revision = *updates.borrow_and_update();
        let pending = search_message(&db, folder, 2, "Готово и без индекса", "").await;
        let held = db.begin_write().await.unwrap();
        let partial = tokio::time::timeout(
            std::time::Duration::from_secs(2),
            index.search_with_status("готово", 10),
        )
        .await
        .expect("search waited for the writer")
        .unwrap();
        assert!(partial.ids.contains(&indexed));
        assert!(partial.incomplete);
        assert!(!updates.has_changed().unwrap());
        held.rollback().await.unwrap();
        tokio::time::timeout(std::time::Duration::from_secs(5), updates.changed())
            .await
            .expect("search index update timed out")
            .unwrap();
        assert_ne!(*updates.borrow_and_update(), revision);
        assert_eq!(*TursoSearch::index_updates(&db).borrow(), *updates.borrow());
        let complete = index.search_with_status("готово", 10).await.unwrap();
        assert_eq!(complete.ids, [pending, indexed]);
        assert!(!complete.incomplete);
        db.close().await;
    }
}
