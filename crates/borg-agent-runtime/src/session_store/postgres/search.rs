//! Cross-session history search.
//!
//! `session_event_search` is a disposable projection: `session_events` remains
//! the only authority, and this table can be dropped and rebuilt at any time.
//! It exists because a cold event body is compressed bytes, so the searchable
//! text has to live somewhere the planner can index -- which is also what keeps
//! compression and search from being in tension.
//!
//! IT IS BUILT OUTSIDE THE WRITE PATH, DELIBERATELY. The SQLite store rebuilds
//! its FTS index inside `ensure_history_projection` while holding the
//! database-wide write lock, so one agent running a history search stalls every
//! other agent's writes -- a measured cause of the stalls this migration exists
//! to fix. Here the projection is filled in its own short transactions, and
//! `append` never touches it.

use anyhow::{Context, Result, ensure};
use sqlx::Row;
use uuid::Uuid;

use super::PostgresSessionStore;
use crate::SessionEvent;
use crate::session_store::{
    MAX_HISTORY_PAYLOAD_BYTES, MAX_HISTORY_QUERY_BYTES, SessionHistoryHit,
    SessionHistoryIndexDocument, SessionHistoryPage, SessionHistoryQuery, SessionHistorySearchMode,
    event_actor, event_kind, history_event_matches_filters, history_index_document_id,
    history_limit, history_match_snippet, history_payload_budget, history_payload_refs,
    history_regex, history_scan_limit,
};

/// Rows projected per transaction. Small enough that a session with a long
/// history never holds one transaction open for the whole backfill.
const PROJECTION_BATCH: i64 = 256;
/// Wall-clock indexing a single all-sessions search may spend before answering.
const GLOBAL_PROJECTION_BUDGET: std::time::Duration = std::time::Duration::from_secs(20);

/// Translate a user's words into a tsquery.
///
/// `websearch_to_tsquery` is used rather than `plainto_tsquery` because it
/// accepts quoted phrases and `or`/`-` the way a person expects from a search
/// box, and it never raises on malformed input.
fn history_tsquery(text: &str) -> Result<String> {
    let trimmed = text.trim();
    ensure!(
        !trimmed.is_empty(),
        "history lexical query has no searchable terms"
    );
    Ok(trimmed.to_string())
}

/// SQL for the shared history filters, with `$n` placeholders appended in a
/// fixed order the caller then binds.
fn history_filter_sql(query: &SessionHistoryQuery, alias: &str, next: &mut usize) -> String {
    let mut sql = String::new();
    if query.event_id.is_some() {
        sql.push_str(&format!(" and {alias}.event_id = ${}", next_index(next)));
    }
    if query.start_sequence.is_some() {
        sql.push_str(&format!(" and {alias}.sequence >= ${}", next_index(next)));
    }
    if query.end_sequence.is_some() {
        sql.push_str(&format!(" and {alias}.sequence <= ${}", next_index(next)));
    }
    if !query.event_kinds.is_empty() {
        sql.push_str(&format!(
            " and {alias}.event_kind = any(${})",
            next_index(next)
        ));
    }
    if !query.actors.is_empty() {
        let index = next_index(next);
        if alias == "e" {
            // A journal row keeps its body compressed, so its actor is read from
            // the search index row the event was written with.
            sql.push_str(&format!(
                " and exists (select 1 from session_event_search a \
                 where a.session_id = e.session_id and a.event_id = e.event_id \
                 and a.actor = any(${index}))"
            ));
        } else {
            sql.push_str(&format!(" and {alias}.actor = any(${index})"));
        }
    }
    sql
}

fn next_index(next: &mut usize) -> usize {
    let index = *next;
    *next += 1;
    index
}

/// Bind the filter values in the same order `history_filter_sql` emitted them.
fn bind_history_filters<'q>(
    mut builder: sqlx::query::Query<'q, sqlx::Postgres, sqlx::postgres::PgArguments>,
    query: &'q SessionHistoryQuery,
) -> sqlx::query::Query<'q, sqlx::Postgres, sqlx::postgres::PgArguments> {
    if let Some(event_id) = query.event_id {
        builder = builder.bind(event_id);
    }
    if let Some(start) = query.start_sequence {
        builder = builder.bind(i64::try_from(start).unwrap_or(i64::MAX));
    }
    if let Some(end) = query.end_sequence {
        builder = builder.bind(i64::try_from(end).unwrap_or(i64::MAX));
    }
    if !query.event_kinds.is_empty() {
        builder = builder.bind(query.event_kinds.clone());
    }
    if !query.actors.is_empty() {
        let actors: Vec<String> = query
            .actors
            .iter()
            .map(|actor| crate::session_store::history_actor_name(*actor).to_string())
            .collect();
        builder = builder.bind(actors);
    }
    builder
}

fn bound_history_text(text: &mut String, budget: &mut usize) -> bool {
    let original = text.len();
    let mut take = original.min(*budget);
    while !text.is_char_boundary(take) {
        take -= 1;
    }
    text.truncate(take);
    *budget -= take;
    take != original
}

fn omit_history_replay(event: &mut serde_json::Value) -> bool {
    let kind = &mut event["kind"];
    if kind["type"] == "provider_event"
        && kind["kind"] == "native_model_message"
        && kind["payload"]["role"] == "assistant"
    {
        return kind["payload"]
            .as_object_mut()
            .is_some_and(|payload| payload.remove("provider_state").is_some());
    }
    if kind["type"] == "subagent_activity" && kind["event"].is_object() {
        return omit_history_replay(&mut kind["event"]);
    }
    false
}

fn bound_history_content(value: &mut serde_json::Value, budget: &mut usize) -> Result<bool> {
    let mut truncated = false;
    match value {
        serde_json::Value::Object(fields) => {
            let model_message = fields.get("type").is_some_and(|v| v == "provider_event")
                && fields
                    .get("kind")
                    .is_some_and(|v| v == "native_model_message");
            for (name, field) in fields {
                if model_message && name == "payload" {
                    truncated |= bound_history_content(field, budget)?;
                    continue;
                }
                if matches!(
                    name.as_str(),
                    "text"
                        | "delta"
                        | "output"
                        | "stdout"
                        | "stderr"
                        | "chunk"
                        | "error"
                        | "input"
                        | "payload"
                        | "message"
                        | "detail"
                        | "final_text"
                        | "objective"
                        | "content"
                        | "description"
                        | "reason"
                        | "command"
                        | "prompt"
                        | "reasoning_content"
                        | "reasoning_details"
                        | "arguments"
                        | "data_base64"
                ) && !field.is_null()
                {
                    if let serde_json::Value::String(text) = field {
                        truncated |= bound_history_text(text, budget);
                    } else {
                        let mut text = serde_json::to_string(field)?;
                        let bytes = text.len();
                        if bound_history_text(&mut text, budget) {
                            *field = serde_json::json!({"preview": text, "byte_len": bytes, "truncated": true});
                            truncated = true;
                        }
                    }
                } else {
                    truncated |= bound_history_content(field, budget)?;
                }
            }
        }
        serde_json::Value::Array(items) => {
            for item in items {
                truncated |= bound_history_content(item, budget)?;
            }
        }
        _ => {}
    }
    Ok(truncated)
}

impl PostgresSessionStore {
    /// The searchable text of one event: its body plus any deferred payloads,
    /// so a search matches what a reader would actually see.
    async fn history_event_body(&self, event: &SessionEvent) -> Result<String> {
        let mut body = serde_json::to_string(event)?;
        let mut references = Vec::new();
        history_payload_refs(&event.kind, &mut references);
        for reference in references {
            let payload = crate::SessionStore::load_payload(self, &reference).await?;
            body.push('\n');
            body.push_str(&String::from_utf8_lossy(&payload));
        }
        Ok(body)
    }

    /// Bring one session's search projection up to date.
    ///
    /// Idempotent and resumable: it only ever inserts rows that are missing, so
    /// an interrupted backfill is finished by the next call. Runs in its own
    /// transactions and never inside an append.
    pub async fn ensure_history_projection(&self, session_id: Uuid) -> Result<u64> {
        let mut projected = 0u64;
        let mut after_sequence = -1i64;
        let batch_limit = usize::try_from(PROJECTION_BATCH).unwrap_or(usize::MAX);
        loop {
            // Find missing sequences through the narrow `(session_id, sequence)`
            // indexes before touching event bodies, and advance by sequence
            // cursor so a multi-batch backfill scans the session once instead
            // of re-checking already-projected prefixes on every batch.
            // Cold rows have to be decoded in Rust, so this cannot be a pure
            // `insert ... select`; the decode is why the projection exists.
            let rows = sqlx::query(
                "with missing as ( \
                     select e.sequence \
                     from session_events e \
                     where e.session_id = $1 \
                       and e.sequence > $2 \
                       and not exists (select 1 from session_event_search s \
                         where s.session_id = e.session_id and s.sequence = e.sequence \
                           and s.sequence > $2) \
                     order by e.sequence limit $3 \
                 ) \
                 select e.sequence, e.event_id, e.event_kind, e.event_json, e.event_body, \
                        e.dict_id \
                 from missing m \
                 join session_events e \
                   on e.session_id = $1 and e.sequence = m.sequence \
                 order by e.sequence",
            )
            .bind(session_id)
            .bind(after_sequence)
            .bind(PROJECTION_BATCH)
            .fetch_all(self.pool())
            .await?;
            if rows.is_empty() {
                return Ok(projected);
            }
            let row_count = rows.len();
            let mut sequences = Vec::with_capacity(row_count);
            let mut event_ids = Vec::with_capacity(row_count);
            let mut event_kinds = Vec::with_capacity(row_count);
            let mut actors = Vec::with_capacity(row_count);
            let mut bodies = Vec::with_capacity(row_count);
            for row in &rows {
                let sequence: i64 = row.try_get("sequence")?;
                let event_id: Uuid = row.try_get("event_id")?;
                let event_kind: String = row.try_get("event_kind")?;
                let json: Option<serde_json::Value> = row.try_get("event_json")?;
                let bytes: Option<Vec<u8>> = row.try_get("event_body")?;
                let dict_id: Option<i32> = row.try_get("dict_id")?;
                let value = self.decode_body(json, bytes, dict_id).await?;
                let event: SessionEvent = serde_json::from_value(value)?;
                sequences.push(sequence);
                event_ids.push(event_id);
                event_kinds.push(event_kind);
                actors.push(event_actor(&event.kind).map(str::to_string));
                bodies.push(self.history_event_body(&event).await?);
                after_sequence = sequence;
            }
            let inserted = sqlx::query(
                "insert into session_event_search \
                 (session_id, sequence, event_id, event_kind, actor, body) \
                 select $1, seq, eid, kind, actor, body \
                 from unnest($2::bigint[], $3::uuid[], $4::text[], $5::text[], $6::text[]) \
                   as t(seq, eid, kind, actor, body) \
                 on conflict (session_id, event_id) do nothing",
            )
            .bind(session_id)
            .bind(&sequences)
            .bind(&event_ids)
            .bind(&event_kinds)
            .bind(&actors)
            .bind(&bodies)
            .execute(self.pool())
            .await?
            .rows_affected();
            projected += inserted;
            if row_count < batch_limit {
                return Ok(projected);
            }
        }
    }

    fn validate_history_query(&self, query: &SessionHistoryQuery) -> Result<Option<String>> {
        if let (Some(start), Some(end)) = (query.start_sequence, query.end_sequence) {
            ensure!(start <= end, "history start_sequence exceeds end_sequence");
        }
        ensure!(
            query.event_kinds.len() <= 64
                && query
                    .event_kinds
                    .iter()
                    .all(|kind| !kind.is_empty() && kind.len() <= 128),
            "history event_kinds must contain at most 64 non-empty typed names"
        );
        ensure!(
            query.actors.len() <= 4,
            "history actors contains more than four values"
        );
        ensure!(
            query.prefilter.is_none() || query.mode == SessionHistorySearchMode::Regex,
            "history prefilter is only valid with regex mode"
        );
        let text = query
            .text
            .as_deref()
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map(str::to_string);
        if let Some(text) = text.as_deref() {
            ensure!(
                text.len() <= MAX_HISTORY_QUERY_BYTES,
                "history query exceeds {MAX_HISTORY_QUERY_BYTES} bytes"
            );
        }
        if let Some(prefilter) = query
            .prefilter
            .as_deref()
            .map(str::trim)
            .filter(|value| !value.is_empty())
        {
            ensure!(
                prefilter.len() <= MAX_HISTORY_QUERY_BYTES,
                "history prefilter exceeds {MAX_HISTORY_QUERY_BYTES} bytes"
            );
        }
        Ok(text)
    }

    /// Search one session's history.
    pub async fn query_history(
        &self,
        session_id: Uuid,
        query: SessionHistoryQuery,
    ) -> Result<SessionHistoryPage> {
        let text = self.validate_history_query(&query)?;
        let session = self.session_row(session_id).await?;
        // A fork's history spans its parent's rows, which carry the parent's
        // ids and sequences. Composing in Rust is the only way to search the
        // renumbered view a caller actually sees.
        if session.inherited_event_count > 0 {
            return self
                .query_history_composed(session_id, &query, text.as_deref())
                .await;
        }
        if text.is_some()
            && let Err(error) = self.ensure_history_projection(session_id).await
        {
            // PostgreSQL caps a tsvector at 1 MiB. One large tool payload
            // must not poison recall of the whole journal; keep it intact
            // and use the existing bounded canonical scanner instead.
            let vector_limit = error.chain().any(|cause| {
                cause.downcast_ref::<sqlx::Error>().is_some_and(|error| {
                    error.as_database_error().is_some_and(|database| {
                        database.code().as_deref() == Some("54000")
                            && database.message().contains("tsvector")
                    })
                })
            });
            if !vector_limit {
                return Err(error);
            }
            let mut page = self
                .query_history_composed(session_id, &query, text.as_deref())
                .await?;
            // The fallback uses the lineage scanner's literal-term matching,
            // not tsvector ranking; expose that distinction to the caller.
            page.backend = "postgres_unindexed_scan".to_string();
            return Ok(page);
        }
        match (text.as_deref(), query.mode) {
            (None, _) => self.query_history_exact(Some(session_id), &query).await,
            (Some(text), SessionHistorySearchMode::Lexical) => {
                self.query_history_lexical(Some(session_id), &query, text)
                    .await
            }
            (Some(text), SessionHistorySearchMode::Regex) => {
                self.query_history_regex(Some(session_id), &query, text)
                    .await
            }
        }
    }

    /// Search EVERY session's history at once.
    ///
    /// This is the capability the migration buys: SQLite's per-file FTS could
    /// only ever answer "what did this session say?", so cross-session recall
    /// meant opening each session in turn. One GIN index answers it here.
    pub async fn query_history_across_sessions(
        &self,
        query: SessionHistoryQuery,
    ) -> Result<SessionHistoryPage> {
        let text = self.validate_history_query(&query)?;
        // Every session must be projected before a global search can be
        // trusted; an unprojected session would silently contribute nothing.
        // Projection is built lazily per session, so a store can hold millions
        // of never-indexed events. Indexing all of them before answering would
        // make the first global search take hours, so each call indexes the
        // most recently active sessions first within a time budget, and a
        // session left over makes the page say so instead of silently
        // contributing nothing.
        //
        // Only sessions active within cache retention are indexed here: the
        // index of an idle session is dropped by `borg storage prune`, and
        // rebuilding every idle session on each global search would grow it
        // back without bound. Searching one of them by session id indexes it.
        let mut unindexed_sessions = 0usize;
        let mut idle_unindexed_sessions = 0usize;
        if text.is_some() {
            let sessions: Vec<(Uuid, bool)> = sqlx::query_as(
                "select id, updated_at > now() - make_interval(days => $1) from sessions \
                 where inherited_event_count = 0 \
                 and exists (select 1 from session_events e where e.session_id = sessions.id \
                   and not exists (select 1 from session_event_search s \
                     where s.session_id = e.session_id and s.sequence = e.sequence)) \
                 order by updated_at desc",
            )
            .bind(i32::try_from(super::storage::IDLE_CACHE_DAYS)?)
            .fetch_all(self.pool())
            .await?;
            let (sessions, idle): (Vec<_>, Vec<_>) =
                sessions.into_iter().partition(|(_, recent)| *recent);
            idle_unindexed_sessions = idle.len();
            let deadline = std::time::Instant::now() + GLOBAL_PROJECTION_BUDGET;
            for (index, (session_id, _)) in sessions.iter().enumerate() {
                if std::time::Instant::now() >= deadline {
                    unindexed_sessions = sessions.len() - index;
                    break;
                }
                // One session over the tsvector cap must not block recall of
                // every other session; it stays unindexed and is counted.
                if self.ensure_history_projection(*session_id).await.is_err() {
                    unindexed_sessions += 1;
                }
            }
        }
        let mut page = match (text.as_deref(), query.mode) {
            (None, _) => self.query_history_exact(None, &query).await?,
            (Some(text), SessionHistorySearchMode::Lexical) => {
                self.query_history_lexical(None, &query, text).await?
            }
            (Some(text), SessionHistorySearchMode::Regex) => {
                self.query_history_regex(None, &query, text).await?
            }
        };
        if unindexed_sessions > 0 {
            page.search_incomplete = true;
            page.truncated = true;
            page.backend = format!(
                "{} ({unindexed_sessions} sessions not yet indexed; each all_sessions search indexes more, newest first)",
                page.backend
            );
        }
        let archived: i64 = if text.is_some() && self.archive_column().await? {
            sqlx::query_scalar("select count(*) from sessions where archive_ref is not null")
                .fetch_one(self.pool())
                .await?
        } else {
            0
        };
        if archived > 0 {
            page.search_incomplete = true;
            page.backend = format!(
                "{} ({archived} archived sessions are not searched; search one by session id to restore and include it)",
                page.backend
            );
        }
        if idle_unindexed_sessions > 0 {
            page.search_incomplete = true;
            page.backend = format!(
                "{} ({idle_unindexed_sessions} sessions idle over {} days are not in the global index; search one by session id to include it)",
                page.backend,
                super::storage::IDLE_CACHE_DAYS
            );
        }
        Ok(page)
    }

    /// A typed or ranged read with no text, straight off the journal.
    async fn query_history_exact(
        &self,
        session_id: Option<Uuid>,
        query: &SessionHistoryQuery,
    ) -> Result<SessionHistoryPage> {
        let limit = history_limit(query);
        let mut next = 1usize;
        let session_clause = match session_id {
            Some(_) => format!("e.session_id = ${}", next_index(&mut next)),
            None => "true".to_string(),
        };
        let filters = history_filter_sql(query, "e", &mut next);
        let order = if query.newest_first { "desc" } else { "asc" };
        let sql = format!(
            "select e.event_json, e.event_body, e.dict_id from session_events e \
             where {session_clause}{filters} order by e.sequence {order} limit ${}",
            next_index(&mut next)
        );
        let mut builder = sqlx::query(sqlx::AssertSqlSafe(sql));
        if let Some(session_id) = session_id {
            builder = builder.bind(session_id);
        }
        builder = bind_history_filters(builder, query);
        let rows = builder
            .bind(i64::try_from(limit + 1).unwrap_or(i64::MAX))
            .fetch_all(self.pool())
            .await?;
        let truncated = rows.len() > limit;
        let mut hits = Vec::new();
        let mut payload_budget = history_payload_budget(query);
        for row in rows.iter().take(limit) {
            let json: Option<serde_json::Value> = row.try_get("event_json")?;
            let bytes: Option<Vec<u8>> = row.try_get("event_body")?;
            let dict_id: Option<i32> = row.try_get("dict_id")?;
            let event: SessionEvent =
                serde_json::from_value(self.decode_body(json, bytes, dict_id).await?)?;
            hits.push(
                self.hydrate_history_hit(event, None, None, query, &mut payload_budget)
                    .await?,
            );
        }
        let scanned_events = hits.len();
        // The query ran in SQL over the whole filtered set, so coverage is
        // complete; only the hit list was capped.
        let covered = (scanned_events > 0).then(|| {
            (
                hits.first().map(|hit| hit.event.sequence),
                hits.last().map(|hit| hit.event.sequence),
            )
        });
        Ok(SessionHistoryPage {
            scanned_to_sequence: covered.and_then(|bounds| bounds.1),
            scanned_from_sequence: covered.and_then(|bounds| bounds.0),
            search_incomplete: false,
            hits,
            backend: "postgres_exact".to_string(),
            scanned_events,
            truncated,
        })
    }

    /// Ranked full-text search over the projection.
    async fn query_history_lexical(
        &self,
        session_id: Option<Uuid>,
        query: &SessionHistoryQuery,
        text: &str,
    ) -> Result<SessionHistoryPage> {
        let limit = history_limit(query);
        let tsquery = history_tsquery(text)?;
        let mut next = 1usize;
        let query_index = next_index(&mut next);
        let session_clause = match session_id {
            Some(_) => format!(" and s.session_id = ${}", next_index(&mut next)),
            None => String::new(),
        };
        let filters = history_filter_sql(query, "s", &mut next);
        let order = if query.newest_first {
            "order by s.sequence desc".to_string()
        } else {
            "order by score desc, s.sequence asc".to_string()
        };
        let sql = format!(
            "select e.event_json, e.event_body, e.dict_id, \
                    ts_rank_cd(s.body_tsv, websearch_to_tsquery('simple', ${query_index})) as score, \
                    ts_headline('simple', s.body, \
                      websearch_to_tsquery('simple', ${query_index}), \
                      'MaxFragments=1,MaxWords=32,MinWords=8,StartSel=[,StopSel=]') as snippet \
             from session_event_search s \
             join session_events e \
               on e.session_id = s.session_id and e.event_id = s.event_id \
             where s.body_tsv @@ websearch_to_tsquery('simple', ${query_index})\
             {session_clause}{filters} {order} limit ${}",
            next_index(&mut next)
        );
        let mut builder = sqlx::query(sqlx::AssertSqlSafe(sql)).bind(tsquery);
        if let Some(session_id) = session_id {
            builder = builder.bind(session_id);
        }
        builder = bind_history_filters(builder, query);
        let rows = builder
            .bind(i64::try_from(limit + 1).unwrap_or(i64::MAX))
            .fetch_all(self.pool())
            .await?;
        let truncated = rows.len() > limit;
        let mut hits = Vec::new();
        let mut payload_budget = history_payload_budget(query);
        for row in rows.iter().take(limit) {
            let json: Option<serde_json::Value> = row.try_get("event_json")?;
            let bytes: Option<Vec<u8>> = row.try_get("event_body")?;
            let dict_id: Option<i32> = row.try_get("dict_id")?;
            let event: SessionEvent =
                serde_json::from_value(self.decode_body(json, bytes, dict_id).await?)?;
            let score: f32 = row.try_get("score")?;
            let snippet: Option<String> = row.try_get("snippet")?;
            hits.push(
                self.hydrate_history_hit(
                    event,
                    snippet,
                    Some(f64::from(score)),
                    query,
                    &mut payload_budget,
                )
                .await?,
            );
        }
        let scanned_events = hits.len();
        // tsvector matched against the whole projection, so coverage is
        // complete however many hits came back.
        let covered = (scanned_events > 0).then(|| {
            (
                hits.first().map(|hit| hit.event.sequence),
                hits.last().map(|hit| hit.event.sequence),
            )
        });
        Ok(SessionHistoryPage {
            scanned_to_sequence: covered.and_then(|bounds| bounds.1),
            scanned_from_sequence: covered.and_then(|bounds| bounds.0),
            search_incomplete: false,
            hits,
            backend: "postgres_tsvector".to_string(),
            scanned_events,
            truncated,
        })
    }

    /// Bounded regex search.
    ///
    /// Postgres cannot run Rust's regex dialect, so candidates are narrowed in
    /// SQL -- by an optional tsquery prefilter -- and the expression is applied
    /// in Rust, exactly as SQLite did.
    async fn query_history_regex(
        &self,
        session_id: Option<Uuid>,
        query: &SessionHistoryQuery,
        text: &str,
    ) -> Result<SessionHistoryPage> {
        let expression = history_regex(text, query.case_sensitive)?;
        let limit = history_limit(query);
        let scan_limit = history_scan_limit(query);
        let prefilter = query
            .prefilter
            .as_deref()
            .map(str::trim)
            .filter(|value| !value.is_empty());

        let mut next = 1usize;
        let prefilter_clause = match prefilter {
            Some(_) => format!(
                " and s.body_tsv @@ websearch_to_tsquery('simple', ${})",
                next_index(&mut next)
            ),
            None => String::new(),
        };
        let session_clause = match session_id {
            Some(_) => format!(" and s.session_id = ${}", next_index(&mut next)),
            None => String::new(),
        };
        let filters = history_filter_sql(query, "s", &mut next);
        let order = if query.newest_first { "desc" } else { "asc" };
        let sql = format!(
            "select e.event_json, e.event_body, e.dict_id, s.body, s.sequence from session_event_search s \
             join session_events e \
               on e.session_id = s.session_id and e.event_id = s.event_id \
             where true{prefilter_clause}{session_clause}{filters} \
             order by s.sequence {order} limit ${}",
            next_index(&mut next)
        );
        let mut builder = sqlx::query(sqlx::AssertSqlSafe(sql));
        if let Some(prefilter) = prefilter {
            builder = builder.bind(history_tsquery(prefilter)?);
        }
        if let Some(session_id) = session_id {
            builder = builder.bind(session_id);
        }
        builder = bind_history_filters(builder, query);
        let rows = builder
            .bind(i64::try_from(scan_limit + 1).unwrap_or(i64::MAX))
            .fetch_all(self.pool())
            .await?;

        let candidate_overflow = rows.len() > scan_limit;
        let mut hits = Vec::new();
        let mut scanned_events = 0;
        let mut covered: Option<(u64, u64)> = None;
        let mut payload_budget = history_payload_budget(query);
        for row in rows.iter().take(scan_limit) {
            scanned_events += 1;
            let sequence = u64::try_from(row.try_get::<i64, _>("sequence")?).unwrap_or_default();
            covered = Some(match covered {
                Some((from, _)) => (from.min(sequence), sequence),
                None => (sequence, sequence),
            });
            let body: String = row.try_get("body")?;
            let Some(found) = expression.find(&body) else {
                continue;
            };
            let json: Option<serde_json::Value> = row.try_get("event_json")?;
            let bytes: Option<Vec<u8>> = row.try_get("event_body")?;
            let dict_id: Option<i32> = row.try_get("dict_id")?;
            let event: SessionEvent =
                serde_json::from_value(self.decode_body(json, bytes, dict_id).await?)?;
            hits.push(
                self.hydrate_history_hit(
                    event,
                    Some(history_match_snippet(&body, found.start(), found.end())),
                    None,
                    query,
                    &mut payload_budget,
                )
                .await?,
            );
            if hits.len() > limit {
                break;
            }
        }
        let truncated = candidate_overflow || hits.len() > limit;
        hits.truncate(limit);
        // The regex pass walks candidates in Rust and can run out of scan
        // budget, so say so and report the window it covered instead of
        // letting a short answer read as a complete one.
        Ok(SessionHistoryPage {
            scanned_to_sequence: covered.map(|bounds| bounds.1),
            scanned_from_sequence: covered.map(|bounds| bounds.0),
            search_incomplete: candidate_overflow,
            hits,
            backend: if prefilter.is_some() {
                "postgres_regex_tsquery_prefilter"
            } else {
                "postgres_regex"
            }
            .to_string(),
            scanned_events,
            truncated,
        })
    }

    /// Search a fork's composed history.
    ///
    /// A fork's inherited rows live in its parent under the parent's ids and
    /// sequences, so the projection cannot answer for the renumbered view the
    /// caller sees. This composes and filters in Rust instead -- bounded by the
    /// scan limit, and correct rather than fast.
    async fn query_history_composed(
        &self,
        session_id: Uuid,
        query: &SessionHistoryQuery,
        text: Option<&str>,
    ) -> Result<SessionHistoryPage> {
        let limit = history_limit(query);
        let scan_limit = history_scan_limit(query);
        let expression = match (text, query.mode) {
            (Some(text), SessionHistorySearchMode::Regex) => {
                Some(history_regex(text, query.case_sensitive)?)
            }
            _ => None,
        };
        let terms: Vec<String> = match (text, query.mode) {
            (Some(text), SessionHistorySearchMode::Lexical) => text
                .split_whitespace()
                .map(|term| {
                    if query.case_sensitive {
                        term.to_string()
                    } else {
                        term.to_lowercase()
                    }
                })
                .collect(),
            _ => Vec::new(),
        };

        let mut events = self
            .composed_events(session_id, None)
            .await?
            .into_iter()
            .filter_map(|event| match history_event_matches_filters(&event, query) {
                Ok(true) => Some(Ok(event)),
                Ok(false) => None,
                Err(error) => Some(Err(error)),
            })
            .collect::<Result<Vec<_>>>()?;
        // Apply filters before choosing the window so sequence cursors and
        // exact-event reads can reach candidates outside the newest window.
        // A text query has to be able to reach the events the caller is
        // actually asking about. Scanning composed history oldest-first and
        // stopping at the scan limit meant any session larger than the limit
        // could only ever match its OLDEST events, so recent history was
        // unsearchable no matter how the query was phrased — a resumed thread
        // could not find work it had just done. Spend the budget on the newest
        // window instead, and report the overflow rather than hiding it.
        let mut candidate_overflow = false;
        if text.is_some() && events.len() > scan_limit {
            events = events.split_off(events.len() - scan_limit);
            candidate_overflow = true;
        }
        if query.newest_first {
            events.reverse();
        }
        let mut hits = Vec::new();
        let mut scanned_events = 0;
        let mut covered: Option<(u64, u64)> = None;
        let mut payload_budget = history_payload_budget(query);
        for event in events {
            if scanned_events >= scan_limit {
                candidate_overflow = true;
                break;
            }
            scanned_events += 1;
            covered = Some(match covered {
                Some((from, to)) => (from.min(event.sequence), to.max(event.sequence)),
                None => (event.sequence, event.sequence),
            });
            let snippet = if let Some(expression) = &expression {
                let body = self.history_event_body(&event).await?;
                let Some(found) = expression.find(&body) else {
                    continue;
                };
                Some(history_match_snippet(&body, found.start(), found.end()))
            } else if !terms.is_empty() {
                let body = self.history_event_body(&event).await?;
                let haystack = if query.case_sensitive {
                    body.clone()
                } else {
                    body.to_lowercase()
                };
                let Some(position) = terms
                    .iter()
                    .all(|term| haystack.contains(term.as_str()))
                    .then(|| haystack.find(terms[0].as_str()))
                    .flatten()
                else {
                    continue;
                };
                Some(history_match_snippet(
                    &body,
                    position,
                    position + terms[0].len(),
                ))
            } else {
                None
            };
            hits.push(
                self.hydrate_history_hit(event, snippet, None, query, &mut payload_budget)
                    .await?,
            );
            if hits.len() > limit {
                break;
            }
        }
        let truncated = candidate_overflow || hits.len() > limit;
        hits.truncate(limit);
        // Forks and resumed sessions come through here, and this path is the
        // one that can silently cover only a slice of a long history. Report
        // the window so a caller can page the rest with start_sequence.
        Ok(SessionHistoryPage {
            scanned_to_sequence: covered.map(|bounds| bounds.1),
            scanned_from_sequence: covered.map(|bounds| bounds.0),
            search_incomplete: candidate_overflow,
            hits,
            backend: "postgres_lineage".to_string(),
            scanned_events,
            truncated,
        })
    }

    async fn hydrate_history_hit(
        &self,
        event: SessionEvent,
        snippet: Option<String>,
        score: Option<f64>,
        query: &SessionHistoryQuery,
        payload_budget: &mut usize,
    ) -> Result<SessionHistoryHit> {
        let mut preview = serde_json::to_value(&event)?;
        let canonical_event_bytes = serde_json::to_vec(&preview)?.len();
        let mut references = Vec::new();
        history_payload_refs(&event.kind, &mut references);
        let canonical_lookup_required = canonical_event_bytes > MAX_HISTORY_PAYLOAD_BYTES
            || references
                .iter()
                .any(|reference| reference.byte_len > MAX_HISTORY_PAYLOAD_BYTES as u64);
        let mut content_truncated = false;
        let opaque_omitted = omit_history_replay(&mut preview);
        let canonical_permitted =
            !opaque_omitted || (query.event_id.is_some() && query.expand_payloads);
        let canonical_fits = canonical_permitted && canonical_event_bytes <= *payload_budget;
        if canonical_fits {
            *payload_budget -= canonical_event_bytes;
        }
        let mut payloads = Vec::new();
        if query.expand_payloads {
            for reference in references {
                if *payload_budget == 0 {
                    content_truncated = true;
                    break;
                }
                let take = (*payload_budget)
                    .min(usize::try_from(reference.byte_len).unwrap_or(usize::MAX));
                let mut connection = self.pool().acquire().await?;
                let slice = super::payloads::read_payload_range(
                    &mut connection,
                    reference.id,
                    None,
                    0,
                    take,
                )
                .await?
                .with_context(|| format!("session payload {} does not exist", reference.id))?;
                ensure!(
                    slice.kind == reference.kind.as_str(),
                    "session payload {} has a different typed kind",
                    reference.id
                );
                ensure!(
                    slice.byte_len == reference.byte_len,
                    "session payload {} length does not match its reference",
                    reference.id
                );
                let bytes = slice.bytes;
                let mut text = String::from_utf8_lossy(&bytes).into_owned();
                let text_truncated = bound_history_text(&mut text, payload_budget);
                let truncated = bytes.len() as u64 != reference.byte_len || text_truncated;
                content_truncated |= truncated;
                payloads.push(crate::SessionHistoryPayload {
                    reference,
                    truncated,
                    text,
                });
            }
        }
        let event_preview = if canonical_fits {
            None
        } else {
            let body_truncated = bound_history_content(&mut preview["kind"], payload_budget)?;
            content_truncated |= opaque_omitted || body_truncated;
            if !opaque_omitted
                && !body_truncated
                && canonical_event_bytes <= MAX_HISTORY_PAYLOAD_BYTES
            {
                None
            } else {
                Some((preview, opaque_omitted))
            }
        };
        // A canonical FTS snippet can include bytes from the omitted replay
        // subtree. The safe event preview still contains the useful text.
        let mut snippet = if event_preview.as_ref().is_some_and(|(_, opaque)| *opaque) {
            None
        } else {
            snippet
        };
        if let Some(text) = &mut snippet {
            content_truncated |= bound_history_text(text, payload_budget);
            if text.is_empty() {
                snippet = None;
            }
        }
        Ok(SessionHistoryHit {
            event,
            snippet,
            score,
            payloads,
            event_preview: event_preview.map(|(preview, _)| preview),
            content_truncated,
            canonical_event_bytes,
            canonical_lookup_required,
        })
    }

    /// Stream records for an external index, cursored by sequence.
    ///
    /// Pull-based on purpose: an external index can be rebuilt from the journal
    /// after loss without joining the write transaction or becoming a second
    /// source of truth.
    pub async fn history_index_documents_after(
        &self,
        session_id: Uuid,
        sequence: u64,
        limit: usize,
    ) -> Result<Vec<SessionHistoryIndexDocument>> {
        let limit = limit.clamp(1, 1_000);
        let events = self
            .composed_events(session_id, None)
            .await?
            .into_iter()
            .filter(|event| event.sequence > sequence)
            .take(limit)
            .collect::<Vec<_>>();
        let mut documents = Vec::with_capacity(events.len());
        for event in events {
            documents.push(SessionHistoryIndexDocument {
                schema_version: 1,
                document_id: history_index_document_id(session_id, event.id),
                session_id,
                event_id: event.id,
                sequence: event.sequence,
                event_kind: event_kind(&event.kind)?,
                actor: event_actor(&event.kind).map(str::to_string),
                created_at: event.created_at,
                content: self.history_event_body(&event).await?,
            });
        }
        Ok(documents)
    }
}

#[cfg(test)]
mod tests {
    use super::super::testing::{ScratchDatabase, test_url};
    use super::*;
    use crate::session_store::SessionStore;
    use crate::{EventActor, MessageStatus, SessionEventKind};

    async fn session_with(store: &PostgresSessionStore, texts: &[(EventActor, &str)]) -> Uuid {
        let session_id = Uuid::new_v4();
        store.create_session(session_id).await.expect("create");
        store
            .append(SessionEvent::new(
                session_id,
                0,
                SessionEventKind::SessionStarted,
            ))
            .await
            .expect("started");
        for (actor, text) in texts {
            store
                .append(SessionEvent::new(
                    session_id,
                    0,
                    SessionEventKind::Message {
                        message_id: Uuid::new_v4(),
                        actor: *actor,
                        text: (*text).to_string(),
                        attachments: Vec::new(),
                        status: MessageStatus::Complete,
                        delivery: None,
                    },
                ))
                .await
                .expect("message");
        }
        session_id
    }

    fn lexical(text: &str) -> SessionHistoryQuery {
        SessionHistoryQuery {
            text: Some(text.to_string()),
            ..Default::default()
        }
    }

    fn hit_texts(page: &SessionHistoryPage) -> Vec<String> {
        page.hits
            .iter()
            .filter_map(|hit| match &hit.event.kind {
                SessionEventKind::Message { text, .. } => Some(text.clone()),
                _ => None,
            })
            .collect()
    }

    #[test]
    fn process_history_payloads_share_the_inline_budget() {
        let output = "process output 🦀".repeat(2048);
        let mut completed = serde_json::json!({
            "type": "runtime_process_completed", "process_id": "process", "pid": 42,
            "status": "exited", "exit_code": 0, "timed_out": false,
            "stdout": output, "stderr": output, "error": output,
            "stdout_omitted_bytes": 0, "stderr_omitted_bytes": 0,
        });
        let canonical = completed.clone();
        let mut streamed = serde_json::json!({
            "type": "runtime_process_output", "process_id": "process",
            "stream": "stdout", "chunk": output,
        });
        let mut budget = 12_000;
        assert!(bound_history_content(&mut completed, &mut budget).unwrap());
        assert!(bound_history_content(&mut streamed, &mut budget).unwrap());
        let used: usize = ["stdout", "stderr", "error"]
            .iter()
            .map(|field| completed[field].as_str().unwrap().len())
            .sum::<usize>()
            + streamed["chunk"].as_str().unwrap().len();
        assert!(used <= 12_000);
        assert_eq!(budget, 12_000 - used);
        assert_eq!(completed["process_id"], canonical["process_id"]);
        assert_eq!(completed["pid"], canonical["pid"]);
        assert_eq!(completed["exit_code"], canonical["exit_code"]);
        assert_eq!(
            completed["stdout_omitted_bytes"],
            canonical["stdout_omitted_bytes"]
        );
        for field in ["stdout", "stderr", "error"] {
            assert!(
                canonical[field]
                    .as_str()
                    .unwrap()
                    .starts_with(completed[field].as_str().unwrap())
            );
        }
    }

    #[tokio::test]
    async fn history_wire_projection_bounds_inline_without_losing_canonical_lookup() {
        let url = test_url().expect("native lane PostgreSQL fixture");
        let scratch = ScratchDatabase::create(&url).await;
        let store = PostgresSessionStore::connect(&scratch.url).await.unwrap();
        let session = Uuid::new_v4();
        store.create_session(session).await.unwrap();
        let opaque = "opaqueReplaySecret".repeat(2048);
        let audit = store.append(SessionEvent::new(session, 0, SessionEventKind::ProviderEvent {
            provider: crate::CodingProvider::Codex, kind: "native_model_message".into(),
            payload: serde_json::json!({"role": "assistant", "content": "opaque recall marker useful text",
                "provider_state": {"protocol": "open_ai_responses", "output": [{"type": "reasoning", "encrypted_content": opaque}]}}),
        })).await.unwrap();
        let tool_input = store.append(SessionEvent::new(session, 0, SessionEventKind::ToolStarted {
            tool_call_id: "tool".into(), name: "example".into(),
            input: serde_json::json!({"role": "assistant", "provider_state": "ordinary tool data", "text": "tool input"}),
            input_ref: None, parent_tool_call_id: None,
        })).await.unwrap();
        let user = store
            .append(SessionEvent::new(
                session,
                0,
                SessionEventKind::Message {
                    message_id: Uuid::new_v4(),
                    actor: EventActor::User,
                    text: format!("user recall marker {}", "useful user text ".repeat(600)),
                    attachments: Vec::new(),
                    status: MessageStatus::Complete,
                    delivery: None,
                },
            ))
            .await
            .unwrap();
        let tool = store
            .append(SessionEvent::new(
                session,
                0,
                SessionEventKind::ToolCompleted {
                    tool_call_id: "tool".into(),
                    output: format!("tool recall marker {}", "useful tool text ".repeat(600)),
                    output_ref: None,
                    is_error: false,
                    input: None,
                    input_ref: None,
                    parent_tool_call_id: None,
                },
            ))
            .await
            .unwrap();
        let page = store
            .query_history(
                session,
                SessionHistoryQuery {
                    max_payload_bytes: Some(1200),
                    ..Default::default()
                },
            )
            .await
            .unwrap();
        assert!(!page.search_incomplete);
        assert!(
            !page.truncated,
            "content omission must not change hit/window completeness"
        );
        let wire = serde_json::to_value(&page).unwrap();
        assert!(!wire.to_string().contains("opaqueReplaySecret"));
        for (hit, expected) in
            wire["hits"]
                .as_array()
                .unwrap()
                .iter()
                .zip([&audit, &tool_input, &user, &tool])
        {
            let displayed = hit.get("event").unwrap_or(&hit["event_preview"]);
            assert_eq!(displayed["id"], expected.id.to_string());
            assert_eq!(displayed["sequence"], expected.sequence);
            assert_eq!(displayed["session_id"], expected.session_id.to_string());
            assert_eq!(
                displayed["created_at"],
                serde_json::to_value(expected.created_at).unwrap()
            );
        }
        let hits = wire["hits"].as_array().unwrap();
        assert!(
            hits[0].get("event").is_none(),
            "omitted replay cannot masquerade as canonical"
        );
        assert_eq!(hits[1]["event"], serde_json::to_value(&tool_input).unwrap());
        assert_eq!(hits[1]["event_projected"], false);
        let decoded: SessionHistoryHit = serde_json::from_value(hits[1].clone()).unwrap();
        assert_eq!(
            serde_json::to_value(&decoded.event).unwrap(),
            serde_json::to_value(&tool_input).unwrap(),
            "ordinary small event wire compatibility"
        );
        let used = hits[0]["event_preview"]["kind"]["payload"]["content"]
            .as_str()
            .unwrap()
            .len()
            + serde_json::to_vec(&hits[1]["event"]).unwrap().len()
            + hits[2]["event_preview"]["kind"]["text"]
                .as_str()
                .unwrap()
                .len()
            + hits[3]["event_preview"]["kind"]["output"]
                .as_str()
                .unwrap()
                .len();
        assert!(used <= 1200);
        assert_eq!(
            hits[1]["event"]["kind"]["input"]["provider_state"],
            "ordinary tool data"
        );
        assert!(
            hits[2]["event_preview"]["kind"]["text"]
                .as_str()
                .unwrap()
                .starts_with("user recall marker")
        );
        for (id, marker) in [(audit.id, "useful text"), (tool.id, "tool recall marker")] {
            let page = store
                .query_history(
                    session,
                    SessionHistoryQuery {
                        text: Some(marker.into()),
                        event_id: Some(id),
                        max_payload_bytes: Some(1200),
                        ..Default::default()
                    },
                )
                .await
                .unwrap();
            let wire = serde_json::to_value(page).unwrap();
            assert!(wire.to_string().contains(marker));
            assert!(!wire.to_string().contains("opaqueReplaySecret"));
            assert_eq!(wire["hits"][0]["content_truncated"], true);
            if id == audit.id {
                assert!(wire["hits"][0]["snippet"].is_null());
            }
        }
        let exact = store
            .query_history(
                session,
                SessionHistoryQuery {
                    event_id: Some(audit.id),
                    expand_payloads: true,
                    max_payload_bytes: Some(MAX_HISTORY_PAYLOAD_BYTES),
                    ..Default::default()
                },
            )
            .await
            .unwrap();
        let wire = serde_json::to_value(&exact).unwrap();
        assert_eq!(
            wire["hits"][0]["event"],
            serde_json::to_value(&audit).unwrap()
        );
        let decoded: SessionHistoryHit = serde_json::from_value(wire["hits"][0].clone()).unwrap();
        assert_eq!(
            serde_json::to_value(&decoded.event).unwrap(),
            serde_json::to_value(&audit).unwrap()
        );
        let canonical = store
            .query_history(
                session,
                SessionHistoryQuery {
                    event_id: Some(audit.id),
                    max_payload_bytes: Some(1),
                    ..Default::default()
                },
            )
            .await
            .unwrap();
        assert_eq!(
            serde_json::to_value(&canonical.hits[0].event).unwrap(),
            serde_json::to_value(&audit).unwrap(),
            "display projection must not mutate the journal or typed event"
        );
        let over_cap = store
            .append(SessionEvent::new(
                session,
                0,
                SessionEventKind::Error {
                    message: "large inline diagnostic ".repeat(60000),
                },
            ))
            .await
            .unwrap();
        let capped = store
            .query_history(
                session,
                SessionHistoryQuery {
                    event_id: Some(over_cap.id),
                    expand_payloads: true,
                    max_payload_bytes: Some(MAX_HISTORY_PAYLOAD_BYTES),
                    ..Default::default()
                },
            )
            .await
            .unwrap();
        let wire = serde_json::to_value(&capped).unwrap();
        assert_eq!(wire["hits"][0]["canonical_lookup_required"], true);
        assert_eq!(wire["hits"][0]["content_truncated"], true);
        assert!(wire["hits"][0].get("event").is_none());
        assert_eq!(
            serde_json::to_value(&capped.hits[0].event).unwrap(),
            serde_json::to_value(&over_cap).unwrap()
        );
        scratch.discard().await;
    }

    #[tokio::test]
    async fn lexical_search_finds_ranks_and_snippets_a_match() {
        let Some(url) = test_url() else {
            eprintln!("skipping: BORG_TEST_SESSIONS_URL is not set");
            return;
        };
        let scratch = ScratchDatabase::create(&url).await;
        let store = PostgresSessionStore::connect_with_pool_size(&scratch.url, 4)
            .await
            .expect("connect");
        let session_id = session_with(
            &store,
            &[
                (EventActor::User, "please migrate the journal to postgres"),
                (EventActor::Assistant, "the migration is under way"),
                (EventActor::Assistant, "unrelated chatter about lunch"),
            ],
        )
        .await;

        let page = store
            .query_history(session_id, lexical("migrate"))
            .await
            .expect("search");
        assert_eq!(page.backend, "postgres_tsvector");
        assert_eq!(
            hit_texts(&page),
            vec!["please migrate the journal to postgres"]
        );
        assert!(
            page.hits[0].score.is_some(),
            "a ranked hit must carry a score"
        );
        assert!(
            page.hits[0]
                .snippet
                .as_deref()
                .is_some_and(|snippet| snippet.contains("migrate")),
            "a hit must show why it matched: {:?}",
            page.hits[0].snippet
        );

        // A word nobody said must not match anything.
        assert!(
            store
                .query_history(session_id, lexical("kubernetes"))
                .await
                .expect("search")
                .hits
                .is_empty()
        );
        scratch.discard().await;
    }

    #[tokio::test]
    async fn search_spans_every_session_at_once() {
        let Some(url) = test_url() else {
            eprintln!("skipping: BORG_TEST_SESSIONS_URL is not set");
            return;
        };
        let scratch = ScratchDatabase::create(&url).await;
        let store = PostgresSessionStore::connect_with_pool_size(&scratch.url, 4)
            .await
            .expect("connect");
        let first = session_with(
            &store,
            &[(EventActor::User, "the deadlock was in the ager")],
        )
        .await;
        let second = session_with(
            &store,
            &[(EventActor::Assistant, "I fixed the deadlock yesterday")],
        )
        .await;
        session_with(&store, &[(EventActor::User, "something else entirely")]).await;

        // The capability SQLite could not offer: one query, every session.
        let page = store
            .query_history_across_sessions(lexical("deadlock"))
            .await
            .expect("global search");
        let sessions: std::collections::HashSet<Uuid> =
            page.hits.iter().map(|hit| hit.event.session_id).collect();
        assert_eq!(page.hits.len(), 2, "both sessions must answer");
        assert!(sessions.contains(&first) && sessions.contains(&second));

        // A single-session search still answers only for that session.
        let scoped = store
            .query_history(first, lexical("deadlock"))
            .await
            .expect("scoped search");
        assert_eq!(scoped.hits.len(), 1);
        assert_eq!(scoped.hits[0].event.session_id, first);
        scratch.discard().await;
    }

    #[tokio::test]
    async fn the_search_projection_is_not_built_by_the_write_path() {
        let Some(url) = test_url() else {
            eprintln!("skipping: BORG_TEST_SESSIONS_URL is not set");
            return;
        };
        let scratch = ScratchDatabase::create(&url).await;
        let store = PostgresSessionStore::connect_with_pool_size(&scratch.url, 4)
            .await
            .expect("connect");
        let session_id = session_with(&store, &[(EventActor::User, "indexed lazily")]).await;

        // Appending must not touch the projection. SQLite rebuilt its FTS index
        // while holding the write lock, which is what stalled other agents.
        let projected: i64 =
            sqlx::query_scalar("select count(*) from session_event_search where session_id = $1")
                .bind(session_id)
                .fetch_one(store.pool())
                .await
                .expect("count");
        assert_eq!(
            projected, 0,
            "append must not populate the search projection"
        );

        store
            .query_history(session_id, lexical("indexed"))
            .await
            .expect("search");
        let projected: i64 =
            sqlx::query_scalar("select count(*) from session_event_search where session_id = $1")
                .bind(session_id)
                .fetch_one(store.pool())
                .await
                .expect("count");
        assert!(projected > 0, "searching must build the projection");

        // Rebuilding is idempotent: a second pass adds nothing.
        assert_eq!(
            store
                .ensure_history_projection(session_id)
                .await
                .expect("reproject"),
            0
        );
        scratch.discard().await;
    }

    #[tokio::test]
    async fn ensure_history_projection_projects_multiple_batches_and_fills_gaps() {
        let Some(url) = test_url() else {
            eprintln!("skipping: BORG_TEST_SESSIONS_URL is not set");
            return;
        };
        let scratch = ScratchDatabase::create(&url).await;
        let store = PostgresSessionStore::connect_with_pool_size(&scratch.url, 4)
            .await
            .expect("connect");
        let session_id = Uuid::new_v4();
        store.create_session(session_id).await.expect("create");
        let extra_messages = usize::try_from(PROJECTION_BATCH).unwrap() + 50;
        let mut events = Vec::with_capacity(extra_messages + 2);
        events.push(SessionEvent::new(
            session_id,
            0,
            SessionEventKind::SessionStarted,
        ));
        for index in 0..extra_messages {
            events.push(SessionEvent::new(
                session_id,
                0,
                SessionEventKind::Message {
                    message_id: Uuid::new_v4(),
                    actor: if index % 2 == 0 {
                        EventActor::User
                    } else {
                        EventActor::Assistant
                    },
                    text: format!("batchmarker_{index:04}"),
                    attachments: Vec::new(),
                    status: MessageStatus::Complete,
                    delivery: None,
                },
            ));
        }
        // Include an actor-less event to exercise NULLs in the bulk UNNEST text[] binding.
        events.push(SessionEvent::new(
            session_id,
            0,
            SessionEventKind::ToolCompleted {
                tool_call_id: "tool-batch-tail".into(),
                output: "toolbatchneedle".into(),
                output_ref: None,
                input: None,
                input_ref: None,
                parent_tool_call_id: None,
                is_error: false,
            },
        ));
        let appended = store.append_batch(events).await.expect("append batch");
        let total = u64::try_from(appended.len()).unwrap();

        assert_eq!(
            store
                .ensure_history_projection(session_id)
                .await
                .expect("initial multi-batch projection"),
            total
        );
        assert_eq!(
            store
                .ensure_history_projection(session_id)
                .await
                .expect("idempotent second pass"),
            0
        );

        // Simulate a partial projection gap in the first batch plus new tail events.
        let gap_sequence = appended[5].sequence;
        let second_gap_sequence =
            appended[usize::try_from(PROJECTION_BATCH).unwrap() + 10].sequence;
        sqlx::query(
            "delete from session_event_search where session_id = $1 and sequence in ($2, $3)",
        )
        .bind(session_id)
        .bind(i64::try_from(gap_sequence).unwrap())
        .bind(i64::try_from(second_gap_sequence).unwrap())
        .execute(store.pool())
        .await
        .expect("delete gap rows");

        store
            .append(SessionEvent::new(
                session_id,
                0,
                SessionEventKind::Message {
                    message_id: Uuid::new_v4(),
                    actor: EventActor::User,
                    text: "postgap_tail_needle".into(),
                    attachments: Vec::new(),
                    status: MessageStatus::Complete,
                    delivery: None,
                },
            ))
            .await
            .expect("append tail");

        assert_eq!(
            store
                .ensure_history_projection(session_id)
                .await
                .expect("gap + tail projection"),
            3
        );
        assert_eq!(
            store
                .ensure_history_projection(session_id)
                .await
                .expect("clean after repair"),
            0
        );

        let gap_hit = store
            .query_history(session_id, lexical("batchmarker_0004"))
            .await
            .expect("search repaired gap");
        assert_eq!(gap_hit.hits.len(), 1);
        assert_eq!(gap_hit.hits[0].event.sequence, gap_sequence);

        let tail_hit = store
            .query_history(session_id, lexical("postgap_tail_needle"))
            .await
            .expect("search tail");
        assert_eq!(tail_hit.hits.len(), 1);

        let actorless_hit = store
            .query_history(session_id, lexical("toolbatchneedle"))
            .await
            .expect("search actorless tool event");
        assert_eq!(actorless_hit.hits.len(), 1);

        scratch.discard().await;
    }

    #[tokio::test]
    async fn oversized_tsvector_falls_back_without_losing_payload_filters_or_pages() {
        use std::fmt::Write as _;

        let Some(url) = test_url() else {
            eprintln!("skipping: BORG_TEST_SESSIONS_URL is not set");
            return;
        };
        let scratch = ScratchDatabase::create(&url).await;
        let store = PostgresSessionStore::connect_with_pool_size(&scratch.url, 4)
            .await
            .expect("connect");
        let session_id = session_with(
            &store,
            &[
                (EventActor::User, "oversizedneedle first"),
                (EventActor::Assistant, "oversizedneedle assistant"),
                (EventActor::User, "oversizedneedle recent"),
            ],
        )
        .await;
        let mut user_events = store
            .read(session_id)
            .await
            .unwrap()
            .into_iter()
            .filter(|event| {
                matches!(
                    event.kind,
                    SessionEventKind::Message {
                        actor: EventActor::User,
                        ..
                    }
                )
            })
            .collect::<Vec<_>>();
        let mut output = String::with_capacity(2_000_000);
        for index in 0..100_000 {
            write!(&mut output, "vectorword{index:06} ").unwrap();
        }
        output.push_str("payloadneedle");
        let oversized = store
            .append(SessionEvent::new(
                session_id,
                0,
                SessionEventKind::ToolCompleted {
                    tool_call_id: "oversized-tool".into(),
                    output: output.clone(),
                    output_ref: None,
                    input: None,
                    input_ref: None,
                    parent_tool_call_id: None,
                    is_error: false,
                },
            ))
            .await
            .unwrap();
        let reference = match &oversized.kind {
            SessionEventKind::ToolCompleted {
                output,
                output_ref: Some(reference),
                ..
            } => {
                assert!(
                    !output.contains("payloadneedle"),
                    "match is beyond the preview"
                );
                reference.clone()
            }
            _ => panic!("large tool output must remain a deferred canonical payload"),
        };
        let latest = store
            .append(SessionEvent::new(
                session_id,
                0,
                SessionEventKind::Message {
                    message_id: Uuid::new_v4(),
                    actor: EventActor::User,
                    text: "oversizedneedle latest".into(),
                    attachments: Vec::new(),
                    status: MessageStatus::Complete,
                    delivery: None,
                },
            ))
            .await
            .unwrap();
        user_events.push(latest.clone());

        let error = store
            .ensure_history_projection(session_id)
            .await
            .expect_err("unique lexemes must exceed PostgreSQL's real tsvector limit");
        let database = error
            .chain()
            .find_map(|cause| cause.downcast_ref::<sqlx::Error>())
            .and_then(sqlx::Error::as_database_error)
            .expect("PostgreSQL projection error");
        assert_eq!(database.code().as_deref(), Some("54000"));
        assert!(database.message().contains("tsvector"));

        let tool_query = SessionHistoryQuery {
            event_id: Some(oversized.id),
            start_sequence: Some(oversized.sequence),
            end_sequence: Some(oversized.sequence),
            event_kinds: vec!["tool_completed".into()],
            limit: Some(1),
            scan_limit: Some(1),
            expand_payloads: true,
            max_payload_bytes: Some(64),
            ..lexical("payloadneedle")
        };
        let page = store
            .query_history(session_id, tool_query.clone())
            .await
            .unwrap();
        assert_eq!(page.backend, "postgres_unindexed_scan");
        assert_eq!(page.hits.len(), 1);
        assert_eq!(page.hits[0].event.id, oversized.id);
        assert_eq!(page.hits[0].event.sequence, oversized.sequence);
        assert!(page.hits[0].score.is_none());
        // Expanded payload text consumes the full shared 64-byte budget.
        assert!(page.hits[0].snippet.is_none());
        assert_eq!(page.hits[0].payloads.len(), 1);
        assert_eq!(page.hits[0].payloads[0].reference.id, reference.id);
        assert_eq!(page.hits[0].payloads[0].text, output[..64]);
        assert!(page.hits[0].payloads[0].truncated);
        assert!(!page.truncated && !page.search_incomplete);
        let excluded = store
            .query_history(
                session_id,
                SessionHistoryQuery {
                    actors: vec![EventActor::Assistant],
                    ..tool_query
                },
            )
            .await
            .unwrap();
        assert!(excluded.hits.is_empty());
        assert!(!excluded.search_incomplete);

        let bounded = SessionHistoryQuery {
            limit: Some(1),
            scan_limit: Some(1),
            ..lexical("payloadneedle")
        };
        let newest = store
            .query_history(session_id, bounded.clone())
            .await
            .unwrap();
        assert!(newest.hits.is_empty());
        assert!(newest.truncated && newest.search_incomplete);
        assert_eq!(newest.scanned_events, 1);
        assert_eq!(newest.scanned_from_sequence, Some(latest.sequence));
        assert_eq!(newest.scanned_to_sequence, Some(latest.sequence));
        let older = store
            .query_history(
                session_id,
                SessionHistoryQuery {
                    end_sequence: Some(newest.scanned_from_sequence.unwrap() - 1),
                    ..bounded
                },
            )
            .await
            .unwrap();
        assert_eq!(older.hits.len(), 1);
        assert_eq!(older.hits[0].event.id, oversized.id);
        assert_eq!(older.scanned_events, 1);
        assert_eq!(older.scanned_from_sequence, Some(oversized.sequence));
        assert_eq!(older.scanned_to_sequence, Some(oversized.sequence));
        assert!(older.search_incomplete);

        let reversed = store
            .query_history(
                session_id,
                SessionHistoryQuery {
                    actors: vec![EventActor::User],
                    event_kinds: vec!["message".into()],
                    newest_first: true,
                    limit: Some(2),
                    scan_limit: Some(2),
                    ..lexical("oversizedneedle")
                },
            )
            .await
            .unwrap();
        assert_eq!(
            reversed
                .hits
                .iter()
                .map(|hit| hit.event.id)
                .collect::<Vec<_>>(),
            vec![user_events[2].id, user_events[1].id]
        );
        assert_eq!(
            reversed.scanned_from_sequence,
            Some(user_events[1].sequence)
        );
        assert_eq!(reversed.scanned_to_sequence, Some(latest.sequence));
        assert_eq!(reversed.scanned_events, 2);
        assert!(reversed.truncated && reversed.search_incomplete);

        let mut start = None;
        for (index, expected) in user_events.iter().enumerate() {
            let page = store
                .query_history(
                    session_id,
                    SessionHistoryQuery {
                        start_sequence: start,
                        actors: vec![EventActor::User],
                        event_kinds: vec!["message".into()],
                        limit: Some(1),
                        scan_limit: Some(100),
                        ..lexical("oversizedneedle")
                    },
                )
                .await
                .unwrap();
            assert_eq!(page.backend, "postgres_unindexed_scan");
            assert_eq!(page.hits.len(), 1);
            assert_eq!(page.hits[0].event.id, expected.id);
            assert!(!page.search_incomplete);
            assert_eq!(page.truncated, index + 1 < user_events.len());
            start = Some(page.hits[0].event.sequence + 1);
        }
        assert_eq!(
            store.load_payload(&reference).await.unwrap(),
            output.as_bytes()
        );
        let persisted = store
            .events_after(session_id, oversized.sequence - 1, 1)
            .await
            .unwrap();
        assert_eq!(persisted[0].id, oversized.id);
        assert_eq!(
            serde_json::to_value(&persisted[0].kind).unwrap(),
            serde_json::to_value(&oversized.kind).unwrap()
        );
        scratch.discard().await;
    }

    #[tokio::test]
    async fn filters_narrow_by_kind_actor_and_sequence() {
        let Some(url) = test_url() else {
            eprintln!("skipping: BORG_TEST_SESSIONS_URL is not set");
            return;
        };
        let scratch = ScratchDatabase::create(&url).await;
        let store = PostgresSessionStore::connect_with_pool_size(&scratch.url, 4)
            .await
            .expect("connect");
        let session_id = session_with(
            &store,
            &[
                (EventActor::User, "shared keyword from the user"),
                (EventActor::Assistant, "shared keyword from the assistant"),
            ],
        )
        .await;

        let by_actor = store
            .query_history(
                session_id,
                SessionHistoryQuery {
                    actors: vec![EventActor::User],
                    ..lexical("shared")
                },
            )
            .await
            .expect("search");
        assert_eq!(hit_texts(&by_actor), vec!["shared keyword from the user"]);

        let by_kind = store
            .query_history(
                session_id,
                SessionHistoryQuery {
                    event_kinds: vec!["session_started".to_string()],
                    ..lexical("shared")
                },
            )
            .await
            .expect("search");
        assert!(
            by_kind.hits.is_empty(),
            "a kind filter must exclude messages"
        );

        // An actor filter works without search text too, straight off the
        // journal.
        let by_actor_exact = store
            .query_history(
                session_id,
                SessionHistoryQuery {
                    actors: vec![EventActor::Assistant],
                    ..Default::default()
                },
            )
            .await
            .expect("actor-filtered read");
        assert_eq!(by_actor_exact.backend, "postgres_exact");
        assert_eq!(
            hit_texts(&by_actor_exact),
            vec!["shared keyword from the assistant"]
        );

        // An empty query is a typed/range read that never consults the index.
        let ranged = store
            .query_history(
                session_id,
                SessionHistoryQuery {
                    start_sequence: Some(2),
                    end_sequence: Some(2),
                    ..Default::default()
                },
            )
            .await
            .expect("range read");
        assert_eq!(ranged.backend, "postgres_exact");
        assert_eq!(ranged.hits.len(), 1);
        assert_eq!(ranged.hits[0].event.sequence, 2);
        scratch.discard().await;
    }

    #[tokio::test]
    async fn regex_search_matches_patterns_a_word_index_cannot() {
        let Some(url) = test_url() else {
            eprintln!("skipping: BORG_TEST_SESSIONS_URL is not set");
            return;
        };
        let scratch = ScratchDatabase::create(&url).await;
        let store = PostgresSessionStore::connect_with_pool_size(&scratch.url, 4)
            .await
            .expect("connect");
        let session_id = session_with(
            &store,
            &[
                (EventActor::Assistant, "error code E1042 was returned"),
                (EventActor::Assistant, "error code E7 was returned"),
            ],
        )
        .await;

        // Two things this pattern has to survive, both learned the hard way:
        // regex runs over the WHOLE serialised event body -- ids, timestamps
        // and all -- and `history_regex` is case-insensitive unless asked
        // otherwise. A bare `E\d{4}` therefore also matches a lowercase `e`
        // followed by four digits inside a random UUID, which made this test
        // fail roughly one run in three depending on the ids generated.
        let page = store
            .query_history(
                session_id,
                SessionHistoryQuery {
                    text: Some(r"code E\d{4}".to_string()),
                    mode: SessionHistorySearchMode::Regex,
                    case_sensitive: true,
                    ..Default::default()
                },
            )
            .await
            .expect("regex search");
        assert_eq!(page.backend, "postgres_regex");
        assert_eq!(hit_texts(&page), vec!["error code E1042 was returned"]);

        // A prefilter narrows candidates before the expression runs.
        let prefiltered = store
            .query_history(
                session_id,
                SessionHistoryQuery {
                    text: Some(r"code E\d{4}".to_string()),
                    mode: SessionHistorySearchMode::Regex,
                    case_sensitive: true,
                    prefilter: Some("returned".to_string()),
                    ..Default::default()
                },
            )
            .await
            .expect("prefiltered regex");
        assert_eq!(prefiltered.backend, "postgres_regex_tsquery_prefilter");
        assert_eq!(
            hit_texts(&prefiltered),
            vec!["error code E1042 was returned"]
        );

        // A prefilter is meaningless for lexical mode and is refused.
        assert!(
            store
                .query_history(
                    session_id,
                    SessionHistoryQuery {
                        prefilter: Some("returned".to_string()),
                        ..lexical("error")
                    }
                )
                .await
                .is_err()
        );
        scratch.discard().await;
    }

    #[tokio::test]
    async fn compressed_history_is_still_searchable() {
        let Some(url) = test_url() else {
            eprintln!("skipping: BORG_TEST_SESSIONS_URL is not set");
            return;
        };
        let scratch = ScratchDatabase::create(&url).await;
        let store = PostgresSessionStore::connect_with_pool_size(&scratch.url, 4)
            .await
            .expect("connect");
        let session_id = session_with(
            &store,
            &[(EventActor::User, "a memorable phrase worth finding")],
        )
        .await;

        // Age the session into the cold tier BEFORE it has ever been projected,
        // so the projection has to decode compressed bodies to build itself.
        sqlx::query("update sessions set updated_at = now() - interval '30 days' where id = $1")
            .bind(session_id)
            .execute(store.pool())
            .await
            .expect("age");
        let outcome = store
            .age_cold_sessions(chrono::Utc::now() - chrono::Duration::days(7), 8)
            .await
            .expect("age");
        assert!(outcome.events_compressed > 0);

        let page = store
            .query_history(session_id, lexical("memorable"))
            .await
            .expect("search compressed history");
        assert_eq!(
            hit_texts(&page),
            vec!["a memorable phrase worth finding"],
            "compression must not make history unsearchable"
        );
        scratch.discard().await;
    }

    /// A fork's composed search must reach the events a caller just produced.
    ///
    /// Regression: the composed scan walked oldest-first and stopped at the
    /// scan limit, so on a session larger than that limit a match anywhere in
    /// the recent history was invisible. The newest window is what a resumed
    /// thread is asking about, so it is the window the budget must cover.
    #[tokio::test]
    async fn a_fork_search_finds_matches_in_its_newest_history() {
        let Some(url) = test_url() else {
            eprintln!("skipping: BORG_TEST_SESSIONS_URL is not set");
            return;
        };
        let scratch = ScratchDatabase::create(&url).await;
        let store = PostgresSessionStore::connect_with_pool_size(&scratch.url, 4)
            .await
            .expect("connect");

        // A parent long enough that its oldest events fill any sane scan limit,
        // then a fork that inherits all of it and says the thing we will search
        // for only at the very end.
        let filler = "filler ".repeat(64);
        let mut texts: Vec<(EventActor, String)> = Vec::new();
        for index in 0..400 {
            texts.push((EventActor::User, format!("{filler}{index}")));
        }
        let borrowed: Vec<(EventActor, &str)> = texts
            .iter()
            .map(|(actor, text)| (*actor, text.as_str()))
            .collect();
        let parent = session_with(&store, &borrowed).await;
        let fork = Uuid::new_v4();
        store
            .fork_session_before(parent, fork, u64::try_from(borrowed.len() + 1).unwrap())
            .await
            .expect("fork");
        store
            .append(SessionEvent::new(
                fork,
                0,
                SessionEventKind::Message {
                    message_id: Uuid::new_v4(),
                    actor: EventActor::User,
                    text: "moved the simulation onto the gpu".to_string(),
                    attachments: Vec::new(),
                    status: MessageStatus::Complete,
                    delivery: None,
                },
            ))
            .await
            .expect("append");

        let page = store
            .query_history(
                fork,
                SessionHistoryQuery {
                    text: Some("gpu".to_string()),
                    scan_limit: Some(16),
                    ..SessionHistoryQuery::default()
                },
            )
            .await
            .expect("query");
        assert!(
            hit_texts(&page).iter().any(|text| text.contains("gpu")),
            "the newest event must be reachable: the scan budget covered only the oldest window"
        );
        // The caller is told the window was partial rather than being handed a
        // quiet, incomplete answer, and is given the range to page.
        assert!(
            page.search_incomplete,
            "a partial window must be reported as incomplete"
        );
        assert!(page.truncated);
        assert!(
            page.scanned_from_sequence.is_some() && page.scanned_to_sequence.is_some(),
            "an incomplete search must say which window it covered"
        );
    }

    #[tokio::test]
    async fn index_documents_stream_forward_from_a_cursor() {
        let Some(url) = test_url() else {
            eprintln!("skipping: BORG_TEST_SESSIONS_URL is not set");
            return;
        };
        let scratch = ScratchDatabase::create(&url).await;
        let store = PostgresSessionStore::connect_with_pool_size(&scratch.url, 4)
            .await
            .expect("connect");
        let session_id = session_with(
            &store,
            &[(EventActor::User, "first"), (EventActor::User, "second")],
        )
        .await;

        let all = store
            .history_index_documents_after(session_id, 0, 100)
            .await
            .expect("documents");
        assert_eq!(all.len(), 3);
        assert_eq!(
            all.iter().map(|doc| doc.sequence).collect::<Vec<_>>(),
            vec![1, 2, 3]
        );
        assert!(all.iter().all(|doc| doc.schema_version == 1));

        // A cursor resumes strictly after what it already consumed.
        let resumed = store
            .history_index_documents_after(session_id, 2, 100)
            .await
            .expect("documents");
        assert_eq!(resumed.len(), 1);
        assert_eq!(resumed[0].sequence, 3);
        assert!(resumed[0].content.contains("second"));
        scratch.discard().await;
    }
}
