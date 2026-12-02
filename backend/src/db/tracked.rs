//! What the tracking page reads and does (AGENTS.md §7.1): the state of a tracked text, its
//! deletion by its author and the human review request.
//!
//! # Deletion
//!
//! A **published or hidden idea** is withdrawn, not erased (owner decision D2, §7.1):
//! `published | hidden → withdrawn` in one transaction. The idea, its analysis, its
//! contributions, reports and rights of reply leave the public site, the API and the exports
//! (regenerated) but stay visible to the admin; the author's token becomes a tombstone, the
//! tokens of the other visitors (contributions, reports, duplicates merged into it) answer
//! « idée retirée par son auteur » (`TrackedView::idea_withdrawn`); the pending review request
//! of the idea and the queued jobs about it and its attached texts go; a pending escalation
//! stays in the admin queue. The withdrawal is not reversible; the purge erases it 12 months
//! later (§7.3).
//!
//! Every other text is erased at once, in one transaction:
//!
//! - **unpublished idea**: the idea row with everything attached to it (history, analyses, embedding,
//!   contributions and reports of other visitors, duplicates merged into it, with their
//!   tracking tokens, which then answer like unknown tokens); a merged duplicate also leaves the
//!   idea it was merged into (whose proposal counter goes down). A published or masked idea
//!   leaves the site at once and the open data exports are regenerated; copies already
//!   downloaded cannot be recalled (§7.4). A pending escalation of the idea goes with it, and
//!   the admin journal records `escalation.deleted_by_author` (identifiers only).
//! - **contribution**: the contribution row and its history; its neutral summary is removed from
//!   the analyses of the idea, and the exports are regenerated if it had been taken into account.
//!   A merged duplicate's summary likewise leaves the analyses of the idea it was merged into.
//! - **report**: the report row, its history and the reporter's contact.
//!
//! In every case the pending review request, the queued jobs about the erased texts and the
//! second opinion explanations (which may paraphrase them) go too; the decision model scores
//! stay, without text, for calibration (§7.3). The author's token becomes a tombstone that
//! confirms the deletion for 30 days.

use serde_json::json;
use sqlx::{PgConnection, PgPool};
use time::{Date, OffsetDateTime};
use uuid::Uuid;

use super::admin_actions::{self, NewAdminAction};
use super::status::{self, Change};
use super::tracking::{self, TokenHash};
use crate::domain::status::IdeaStatus;
use crate::domain::types::{Actor, ReviewOutcome, ReviewRequestStatus, TargetKind};
use crate::jobs::pipeline::regenerate_exports_now;
use crate::moderation::Target;

/// State of a tracked text.
#[derive(Debug, Clone, PartialEq, Eq, sqlx::FromRow)]
pub struct TrackedView {
    pub status: String,
    /// Day of the submission (Europe/Paris).
    pub submitted_on: Date,
    /// Published idea concerned: the idea itself, the idea a duplicate was merged into, or the
    /// idea of a contribution or a report. `None` while it is not published.
    pub idea_slug: Option<String>,
    pub idea_title: Option<String>,
    /// Outcome of the review of a report.
    pub report_outcome: Option<String>,
    /// The idea concerned (of a contribution, a report or a merged duplicate) was withdrawn by
    /// its author: « idée retirée par son auteur ».
    pub idea_withdrawn: bool,
}

impl TrackedView {
    pub fn report_outcome(&self) -> Option<ReviewOutcome> {
        self.report_outcome.as_deref().and_then(|o| o.parse().ok())
    }
}

const IDEA_VIEW_SQL: &str = "SELECT i.status,
        (i.created_at AT TIME ZONE 'Europe/Paris')::date AS submitted_on,
        coalesce(CASE WHEN i.status = 'published' THEN i.slug END,
                 CASE WHEN p.status = 'published' THEN p.slug END) AS idea_slug,
        coalesce(CASE WHEN i.status = 'published' THEN i.title END,
                 CASE WHEN p.status = 'published' THEN p.title END) AS idea_title,
        NULL::text AS report_outcome,
        coalesce(p.status = 'withdrawn', false) AS idea_withdrawn
    FROM ideas i
    LEFT JOIN ideas p ON p.id = i.parent_idea_id
    WHERE i.id = $1";

const CONTRIBUTION_VIEW_SQL: &str = "SELECT c.status,
        (c.created_at AT TIME ZONE 'Europe/Paris')::date AS submitted_on,
        CASE WHEN i.status = 'published' THEN i.slug END AS idea_slug,
        CASE WHEN i.status = 'published' THEN i.title END AS idea_title,
        NULL::text AS report_outcome,
        i.status = 'withdrawn' AS idea_withdrawn
    FROM contributions c JOIN ideas i ON i.id = c.idea_id
    WHERE c.id = $1";

const REPORT_VIEW_SQL: &str = "SELECT r.status,
        (r.created_at AT TIME ZONE 'Europe/Paris')::date AS submitted_on,
        CASE WHEN i.status = 'published' THEN i.slug END AS idea_slug,
        CASE WHEN i.status = 'published' THEN i.title END AS idea_title,
        rr.outcome AS report_outcome,
        i.status = 'withdrawn' AS idea_withdrawn
    FROM reports r
    JOIN ideas i ON i.id = r.idea_id
    LEFT JOIN report_reviews rr ON rr.id = r.review_id
    WHERE r.id = $1";

/// State of a tracked text, `None` when it no longer exists.
pub async fn view(pool: &PgPool, target: Target) -> sqlx::Result<Option<TrackedView>> {
    let sql = match target.kind {
        TargetKind::Idea => IDEA_VIEW_SQL,
        TargetKind::Contribution => CONTRIBUTION_VIEW_SQL,
        TargetKind::Report => REPORT_VIEW_SQL,
    };
    sqlx::query_as(sql)
        .bind(target.id)
        .fetch_optional(pool)
        .await
}

/// The human review request of a text: day of the request and state.
pub async fn review_request(
    pool: &PgPool,
    target: Target,
) -> sqlx::Result<Option<(Date, ReviewRequestStatus)>> {
    let row: Option<(Date, String)> = sqlx::query_as(
        "SELECT (created_at AT TIME ZONE 'Europe/Paris')::date, status FROM review_requests
         WHERE target_kind = $1 AND target_id = $2",
    )
    .bind(target.kind.as_str())
    .bind(target.id)
    .fetch_optional(pool)
    .await?;
    row.map(|(day, status)| {
        let status = status
            .parse()
            .map_err(|err: crate::domain::UnknownVariant| sqlx::Error::Decode(err.into()))?;
        Ok((day, status))
    })
    .transpose()
}

/// Stores a human review request; `None` when one already exists for the text. The caller
/// checks that the text is the subject of an automated decision and masks the message.
pub async fn insert_review_request(
    pool: &PgPool,
    target: Target,
    message: Option<&str>,
) -> sqlx::Result<Option<Date>> {
    sqlx::query_scalar(
        "INSERT INTO review_requests (target_kind, target_id, message) VALUES ($1, $2, $3)
         ON CONFLICT (target_kind, target_id) DO NOTHING
         RETURNING (created_at AT TIME ZONE 'Europe/Paris')::date",
    )
    .bind(target.kind.as_str())
    .bind(target.id)
    .bind(message)
    .fetch_optional(pool)
    .await
}

/// Erases what refers to texts about to be deleted: review requests, second opinion
/// explanations and queued jobs. `ids` are of kind `kind`.
async fn erase_traces(conn: &mut PgConnection, kind: TargetKind, ids: &[Uuid]) -> sqlx::Result<()> {
    if ids.is_empty() {
        return Ok(());
    }
    sqlx::query("DELETE FROM review_requests WHERE target_kind = $1 AND target_id = ANY($2)")
        .bind(kind.as_str())
        .bind(ids)
        .execute(&mut *conn)
        .await?;
    sqlx::query(
        "UPDATE screenings SET second_opinion_explanation = NULL
         WHERE target_kind = $1 AND target_id = ANY($2)
           AND second_opinion_explanation IS NOT NULL",
    )
    .bind(kind.as_str())
    .bind(ids)
    .execute(&mut *conn)
    .await?;
    let texts: Vec<String> = ids.iter().map(Uuid::to_string).collect();
    sqlx::query(
        "DELETE FROM jobs WHERE status = 'queued' AND payload->>'target_kind' = $1
           AND payload->>'target_id' = ANY($2)",
    )
    .bind(kind.as_str())
    .bind(&texts)
    .execute(&mut *conn)
    .await?;
    Ok(())
}

/// Deletes the tokens of texts deleted with another one (their authors did not ask: their
/// tokens answer like unknown ones).
async fn delete_tokens(
    conn: &mut PgConnection,
    kind: TargetKind,
    ids: &[Uuid],
) -> sqlx::Result<()> {
    sqlx::query("DELETE FROM tracking_tokens WHERE target_kind = $1 AND target_id = ANY($2)")
        .bind(kind.as_str())
        .bind(ids)
        .execute(&mut *conn)
        .await
        .map(|_| ())
}

async fn ids(conn: &mut PgConnection, sql: &'static str, id: Uuid) -> sqlx::Result<Vec<Uuid>> {
    sqlx::query_scalar(sql).bind(id).fetch_all(&mut *conn).await
}

async fn delete_idea(conn: &mut PgConnection, id: Uuid) -> sqlx::Result<()> {
    let row: Option<(String, Option<Uuid>)> =
        sqlx::query_as("SELECT status, parent_idea_id FROM ideas WHERE id = $1 FOR UPDATE")
            .bind(id)
            .fetch_optional(&mut *conn)
            .await?;
    let Some((status, parent)) = row else {
        return Ok(());
    };
    // A pending escalation (serious content awaiting transmission to PHAROS, §7.5) goes with
    // the idea: the admin journal keeps a trace of it, identifiers only (AUTHZ-1).
    let escalation: Option<(Uuid, OffsetDateTime)> = sqlx::query_as(
        "SELECT id, created_at FROM escalations WHERE idea_id = $1 AND status = 'pending'
         FOR UPDATE",
    )
    .bind(id)
    .fetch_optional(&mut *conn)
    .await?;
    if let Some((escalation_id, created_at)) = escalation {
        let created_at = created_at
            .format(&time::format_description::well_known::Rfc3339)
            .map_err(|err| sqlx::Error::Encode(err.into()))?;
        admin_actions::record(
            conn,
            &NewAdminAction::new("escalation.deleted_by_author")
                .target("idea", id)
                .details(json!({
                    "escalation_id": escalation_id,
                    "escalation_created_at": created_at,
                })),
        )
        .await?;
        tracing::warn!(
            idea_id = %id,
            escalation_id = %escalation_id,
            "escalated idea deleted by its author before the escalation was handled"
        );
    }
    let contributions = ids(conn, "SELECT id FROM contributions WHERE idea_id = $1", id).await?;
    let reports = ids(conn, "SELECT id FROM reports WHERE idea_id = $1", id).await?;
    let duplicates = ids(conn, "SELECT id FROM ideas WHERE parent_idea_id = $1", id).await?;
    let mut idea_ids = duplicates.clone();
    idea_ids.push(id);

    erase_traces(conn, TargetKind::Idea, &idea_ids).await?;
    erase_traces(conn, TargetKind::Contribution, &contributions).await?;
    erase_traces(conn, TargetKind::Report, &reports).await?;
    sqlx::query("DELETE FROM jobs WHERE status = 'queued' AND payload->>'idea_id' = $1")
        .bind(id.to_string())
        .execute(&mut *conn)
        .await?;
    delete_tokens(conn, TargetKind::Idea, &duplicates).await?;
    delete_tokens(conn, TargetKind::Contribution, &contributions).await?;
    delete_tokens(conn, TargetKind::Report, &reports).await?;

    // A merged duplicate: the summary of its text leaves the analyses of the parent (PRIV-7).
    if let Some(parent) = parent {
        let doublons = ids(
            conn,
            "SELECT id FROM contributions WHERE source_idea_id = $1",
            id,
        )
        .await?;
        for doublon in doublons {
            remove_considered(conn, parent, doublon).await?;
        }
    }
    // Foreign keys without cascade first: the contributions (including the duplicates merged
    // into this idea, and the one this idea became if it was merged), then the duplicates.
    sqlx::query("DELETE FROM contributions WHERE idea_id = $1 OR source_idea_id = $1")
        .bind(id)
        .execute(&mut *conn)
        .await?;
    sqlx::query("DELETE FROM ideas WHERE parent_idea_id = $1")
        .bind(id)
        .execute(&mut *conn)
        .await?;
    sqlx::query("DELETE FROM ideas WHERE id = $1")
        .bind(id)
        .execute(&mut *conn)
        .await?;
    if let Some(parent) = parent {
        sqlx::query(
            "UPDATE ideas SET proposal_count = greatest(proposal_count - 1, 1) WHERE id = $1",
        )
        .bind(parent)
        .execute(&mut *conn)
        .await?;
    }
    if matches!(status.as_str(), "published" | "hidden") || parent.is_some() {
        regenerate_exports_now(&mut *conn).await?;
    }
    Ok(())
}

/// Withdraws a published or hidden idea (see the module documentation). Returns `false`, without
/// any change, when the idea is not (or no longer) published or hidden: the caller then erases
/// it like any unpublished text.
async fn withdraw_idea(conn: &mut PgConnection, id: Uuid) -> sqlx::Result<bool> {
    let current = match status::lock::<IdeaStatus>(conn, id).await {
        Ok(current) => current,
        Err(status::StatusError::Database(err)) => return Err(err),
        Err(err) => return Err(sqlx::Error::Protocol(err.to_string())),
    };
    let Some(from) = current.filter(|s| s.has_publication()) else {
        return Ok(false);
    };
    let change = Change::by(Actor::Author)
        .reason("author_withdrawal")
        .details(json!({ "withdrawn_from": from.as_str() }));
    // Dated first: a withdrawn idea always has its withdrawal date (`ideas_withdrawn_dated`).
    sqlx::query("UPDATE ideas SET withdrawn_at = now(), withdrawn_from = $2 WHERE id = $1")
        .bind(id)
        .bind(from.as_str())
        .execute(&mut *conn)
        .await?;
    match status::transition(conn, id, IdeaStatus::Withdrawn, &change).await {
        Ok(_) => {}
        Err(status::StatusError::Database(err)) => return Err(err),
        Err(err) => return Err(sqlx::Error::Protocol(err.to_string())),
    }
    // The author's pending review request (against a masking) has no object any more.
    erase_review_request(conn, TargetKind::Idea, id).await?;
    // No more work about the idea nor the texts attached to it: no analysis, no report review,
    // no screening of a contribution or a report that can no longer be published.
    let contributions = ids(conn, "SELECT id FROM contributions WHERE idea_id = $1", id).await?;
    let reports = ids(conn, "SELECT id FROM reports WHERE idea_id = $1", id).await?;
    sqlx::query("DELETE FROM jobs WHERE status = 'queued' AND payload->>'idea_id' = $1")
        .bind(id.to_string())
        .execute(&mut *conn)
        .await?;
    for (kind, ids) in [
        (TargetKind::Contribution, &contributions),
        (TargetKind::Report, &reports),
    ] {
        let texts: Vec<String> = ids.iter().map(Uuid::to_string).collect();
        sqlx::query(
            "DELETE FROM jobs WHERE status = 'queued' AND payload->>'target_kind' = $1
               AND payload->>'target_id' = ANY($2)",
        )
        .bind(kind.as_str())
        .bind(&texts)
        .execute(&mut *conn)
        .await?;
    }
    let escalated: bool = sqlx::query_scalar(
        "SELECT EXISTS (SELECT 1 FROM escalations WHERE idea_id = $1 AND status = 'pending')",
    )
    .bind(id)
    .fetch_one(&mut *conn)
    .await?;
    if escalated {
        tracing::warn!(
            idea_id = %id,
            "escalated idea withdrawn by its author: it stays in the escalation queue"
        );
    }
    regenerate_exports_now(&mut *conn).await?;
    Ok(true)
}

async fn erase_review_request(
    conn: &mut PgConnection,
    kind: TargetKind,
    id: Uuid,
) -> sqlx::Result<()> {
    sqlx::query("DELETE FROM review_requests WHERE target_kind = $1 AND target_id = $2")
        .bind(kind.as_str())
        .bind(id)
        .execute(&mut *conn)
        .await
        .map(|_| ())
}

/// Removes the neutral summary of contribution `contribution` from `contributions_considered` in
/// every analysis of `idea_id`.
async fn remove_considered(
    conn: &mut PgConnection,
    idea_id: Uuid,
    contribution: Uuid,
) -> sqlx::Result<()> {
    sqlx::query(
        "UPDATE analyses SET content = jsonb_set(content, '{contributions_considered}',
             coalesce((SELECT jsonb_agg(e) FROM jsonb_array_elements(content->'contributions_considered') e
                       WHERE e->>'contribution_id' IS DISTINCT FROM $2), '[]'::jsonb))
         WHERE idea_id = $1 AND jsonb_typeof(content->'contributions_considered') = 'array'",
    )
    .bind(idea_id)
    .bind(contribution.to_string())
    .execute(&mut *conn)
    .await
    .map(|_| ())
}

async fn delete_contribution(conn: &mut PgConnection, id: Uuid) -> sqlx::Result<()> {
    let row: Option<(String, Uuid)> =
        sqlx::query_as("SELECT status, idea_id FROM contributions WHERE id = $1 FOR UPDATE")
            .bind(id)
            .fetch_optional(&mut *conn)
            .await?;
    let Some((status, idea_id)) = row else {
        return Ok(());
    };
    erase_traces(conn, TargetKind::Contribution, &[id]).await?;
    // The neutral summary written by an analysis goes with the contribution.
    remove_considered(conn, idea_id, id).await?;
    sqlx::query("DELETE FROM contributions WHERE id = $1")
        .bind(id)
        .execute(&mut *conn)
        .await?;
    if status == "integrated" {
        regenerate_exports_now(&mut *conn).await?;
    }
    Ok(())
}

async fn delete_report(conn: &mut PgConnection, id: Uuid) -> sqlx::Result<()> {
    erase_traces(conn, TargetKind::Report, &[id]).await?;
    sqlx::query("DELETE FROM reports WHERE id = $1")
        .bind(id)
        .execute(&mut *conn)
        .await
        .map(|_| ())
}

/// Deletes a text at its author's request (see the module documentation) and turns the token
/// `hash` into a tombstone.
pub async fn delete(pool: &PgPool, target: Target, hash: &TokenHash) -> sqlx::Result<()> {
    let mut tx = pool.begin().await?;
    match target.kind {
        TargetKind::Idea => {
            if !withdraw_idea(&mut tx, target.id).await? {
                delete_idea(&mut tx, target.id).await?;
            }
        }
        TargetKind::Contribution => delete_contribution(&mut tx, target.id).await?,
        TargetKind::Report => delete_report(&mut tx, target.id).await?,
    }
    tracking::mark_deleted(&mut *tx, hash).await?;
    tx.commit().await?;
    tracing::info!(
        target_kind = target.kind.as_str(),
        target_id = %target.id,
        "text deleted by its author"
    );
    Ok(())
}
