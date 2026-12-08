//! Поиск. Трейт `SearchIndex`: старт на SQLite FTS5, миграция на Tantivy при росте.
//! Тот же индекс доступен внешнему API как источник поиска.

use crate::model::MessageMeta;
use crate::storage::Db;
use crate::{Core, Result};
use std::collections::HashSet;

#[async_trait::async_trait]
pub trait SearchIndex: Send + Sync {
    /// Проиндексировать тело письма (метаданные индексируются триггером БД).
    async fn index_body(&self, message_id: i64, body_text: &str) -> Result<()>;
    /// Полнотекстовый поиск, вернуть id писем.
    async fn search(&self, query: &str, limit: i64) -> Result<Vec<i64>>;

    async fn search_page(&self, query: &str, limit: i64, offset: i64) -> Result<Vec<i64>> {
        let offset = offset.max(0);
        let limit = limit.max(0);
        Ok(self
            .search(query, offset.saturating_add(limit))
            .await?
            .into_iter()
            .skip(offset as usize)
            .take(limit as usize)
            .collect())
    }
}

/// Реализация на SQLite FTS5.
pub struct Fts5Index {
    db: Db,
}

impl Fts5Index {
    pub fn new(db: Db) -> Self {
        Self { db }
    }
}

#[async_trait::async_trait]
impl SearchIndex for Fts5Index {
    async fn index_body(&self, message_id: i64, body_text: &str) -> Result<()> {
        sqlx::query("UPDATE messages_fts SET body = ? WHERE rowid = ?")
            .bind(body_text)
            .bind(message_id)
            .execute(&self.db.write_pool)
            .await?;
        Ok(())
    }

    async fn search(&self, query: &str, limit: i64) -> Result<Vec<i64>> {
        self.search_page(query, limit, 0).await
    }

    async fn search_page(&self, query: &str, limit: i64, offset: i64) -> Result<Vec<i64>> {
        let rows: Vec<(i64,)> = sqlx::query_as(
            "SELECT rowid FROM messages_fts WHERE messages_fts MATCH ? ORDER BY rank, rowid LIMIT ? OFFSET ?",
        )
        .bind(query)
        .bind(limit)
        .bind(offset)
        .fetch_all(&self.db.pool)
        .await?;
        Ok(rows.into_iter().map(|r| r.0).collect())
    }
}

const SEARCH_PAGE_SIZE: i64 = 128;

#[derive(Default)]
struct MessageFilters {
    sender: Option<String>,
    attachments_only: bool,
}

impl MessageFilters {
    fn parse(query: &str) -> (Self, String) {
        let mut filters = Self::default();
        let mut words = Vec::new();
        for token in query.split_whitespace() {
            let lower = token.to_lowercase();
            if let Some(value) = lower
                .strip_prefix("from:")
                .filter(|value| !value.is_empty())
            {
                filters.sender = Some(value.to_owned());
            } else if matches!(lower.as_str(), "has:attachment" | "has:attachments") {
                filters.attachments_only = true;
            } else {
                words.push(token);
            }
        }
        (filters, words.join(" "))
    }

    fn matches(&self, message: &MessageMeta) -> bool {
        (!self.attachments_only || message.has_attachments)
            && self.sender.as_ref().is_none_or(|sender| {
                format!(
                    "{} {}",
                    message.from.name.as_deref().unwrap_or_default(),
                    message.from.email
                )
                .to_lowercase()
                .contains(sender)
            })
    }
}

/// Общий поиск окна и внешнего API. Предел относится к подходящим письмам,
/// включая результаты других раскладок.
pub async fn find_messages(
    core: &Core,
    query: &str,
    limit: usize,
    allow_typos: bool,
) -> Result<Vec<MessageMeta>> {
    if limit == 0 {
        return Ok(Vec::new());
    }
    let (filters, words) = MessageFilters::parse(query);
    if words.is_empty() {
        let mut result = Vec::new();
        let mut offset = 0;
        loop {
            let page = core
                .db
                .list_recent_messages_page(SEARCH_PAGE_SIZE, offset)
                .await?;
            let read = page.len() as i64;
            result.extend(
                page.into_iter()
                    .filter(|message| filters.matches(message))
                    .take(limit - result.len()),
            );
            if result.len() >= limit || read < SEARCH_PAGE_SIZE {
                return Ok(result);
            }
            offset += read;
        }
    }
    let layouts = layout_variants(&words);
    let exact = layouts.iter().filter_map(|text| prefix_query(text));
    let found = find_in_text_queries(core, &filters, exact, limit).await?;
    if found.is_empty() && allow_typos {
        let corrected = layouts
            .iter()
            .flat_map(|text| typo_prefix_queries(text).into_iter().skip(1));
        return find_in_text_queries(core, &filters, corrected, limit).await;
    }
    Ok(found)
}

async fn find_in_text_queries(
    core: &Core,
    filters: &MessageFilters,
    queries: impl Iterator<Item = String>,
    limit: usize,
) -> Result<Vec<MessageMeta>> {
    let mut result = Vec::new();
    let mut included = HashSet::new();
    let mut tried = HashSet::new();
    for query in queries {
        if !tried.insert(query.clone()) {
            continue;
        }
        let mut offset = 0;
        loop {
            let mut ids = core
                .search
                .search_page(&query, SEARCH_PAGE_SIZE, offset)
                .await?;
            let read = ids.len() as i64;
            ids.retain(|id| !included.contains(id));
            for message in core.db.list_messages_by_ids(&ids).await? {
                if filters.matches(&message) {
                    included.insert(message.id);
                    result.push(message);
                    if result.len() == limit {
                        return Ok(result);
                    }
                }
            }
            if read < SEARCH_PAGE_SIZE {
                break;
            }
            offset += read;
        }
    }
    Ok(result)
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

/// Безопасный префиксный запрос FTS5. Благодаря `*` поиск начинает находить
/// слова уже с двух введённых символов (`дро` -> `Дром`, `ошь` -> `Jimny`
/// после преобразования раскладки). Кавычки исключают влияние FTS-операторов,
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
    use super::{layout_variants, prefix_query, typo_prefix_queries};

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
}
