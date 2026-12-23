use crate::families::types::CaptureMode;
use crate::generation_error::JobErrorCode;
use crate::model::{CrawlRequest, Report, digest};
use anyhow::{Context, Result, ensure};
use sqlx::{
    Row, SqlitePool,
    sqlite::{SqliteConnectOptions, SqliteJournalMode, SqlitePoolOptions},
};
use std::{path::Path, time::Duration};
use uuid::Uuid;
type FrontierCheckpoint = (Option<String>, Option<String>, i64, bool, bool);

#[derive(Clone)]
pub struct Store(pub SqlitePool);

/// An HTP scan's report is given up at this many failed deliveries: about 24
/// hours of trying, since the back-off grows to one hour.
pub const MAX_SCAN_DELIVERY_ATTEMPTS: i64 = 30;

/// An HTP scan's report is given up at this many answers that HTP was reached
/// but took too long over it: after about 8 minutes, so a report that can never
/// be accepted in time does not hold the queue for a day.
pub const MAX_SCAN_SLOW_ANSWERS: i64 = 5;

/// `$head`, the jobs whose details have expired, `$tail`. A delivered job expires
/// 30 days after it was made. A scan expires 30 days after it was closed, however
/// it ended; an open one never does.
macro_rules! expired {
    ($head:literal, $tail:literal) => {
        concat!(
            $head,
            "((scan IS NULL AND delivery_state='delivered' AND created < unixepoch()-2592000)
            OR (scan='closed' AND coalesce(closed_at,created) < unixepoch()-2592000))",
            $tail
        )
    };
}

/// Where an open HTP scan stands.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ScanProgress {
    Working,
    Delivered,
    /// The fixed error code to report to HTP.
    Failed(String),
}

#[derive(Debug)]
pub struct ReportTooLarge;
impl std::fmt::Display for ReportTooLarge {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "report exceeds delivery limit")
    }
}
impl std::error::Error for ReportTooLarge {}

/// The request id already names a job with another request or execution mode.
#[derive(Debug)]
pub struct RequestConflict(&'static str);
impl std::fmt::Display for RequestConflict {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.0)
    }
}
impl std::error::Error for RequestConflict {}
#[derive(serde::Serialize)]
pub struct JobView {
    pub request_id: String,
    pub state: String,
    pub delivery_state: String,
    pub attempts: i64,
    pub error: Option<String>,
}
/// What a capture evidence write may do for this job.
#[derive(Clone, Copy, PartialEq, Eq)]
enum CaptureGate {
    /// A running local job: replays must match byte for byte.
    Local,
    /// A running standard `wire2` job: it can resume after a restart, so a fresh
    /// discovery run may replace the finished one the earlier attempt saved.
    Wire2,
    /// A cancelled `wire2` job: nothing is written; the crawl loop reports `cancelled`.
    Cancelled,
}
/// A job that may record capture evidence: a running local job, or a running
/// standard job that was first claimed with `capture_mode='wire2'`.
async fn ensure_capture_running(tx: &mut sqlx::SqliteConnection, id: &str) -> Result<CaptureGate> {
    let state: Option<(String, Option<String>, Option<String>)> =
        sqlx::query_as("SELECT state,execution_mode,capture_mode FROM jobs WHERE id=?")
            .bind(id)
            .fetch_optional(&mut *tx)
            .await?;
    let gate = match state {
        Some((state, Some(mode), _)) if state == "local_running" && mode == "local" => {
            Some(CaptureGate::Local)
        }
        Some((state, Some(mode), Some(capture))) if mode == "standard" && capture == "wire2" => {
            match state.as_str() {
                "running" => Some(CaptureGate::Wire2),
                "cancelled" => Some(CaptureGate::Cancelled),
                _ => None,
            }
        }
        _ => None,
    };
    gate.context("job is not local running")
}
impl Store {
    pub async fn open(path: &str) -> Result<Self> {
        if let Some(parent) = Path::new(path).parent() {
            tokio::fs::create_dir_all(parent).await?;
        }
        let opts = SqliteConnectOptions::new()
            .filename(path)
            .create_if_missing(true)
            .journal_mode(SqliteJournalMode::Wal)
            // Sorters and temp tables stay in memory. The worker runs on a read-only
            // root filesystem with no /tmp, where a spill to a temp file fails with
            // SQLITE_IOERR_GETTEMPPATH (6410). Per connection, so set it here.
            .pragma("temp_store", "MEMORY")
            .busy_timeout(Duration::from_secs(10));
        let pool = SqlitePoolOptions::new()
            .max_connections(4)
            .connect_with(opts)
            .await?;
        sqlx::raw_sql("CREATE TABLE IF NOT EXISTS jobs (
            id TEXT PRIMARY KEY, request TEXT NOT NULL, state TEXT NOT NULL DEFAULT 'queued',
            started_at TEXT, report TEXT, report_hash TEXT, error TEXT,
            delivery_state TEXT NOT NULL DEFAULT 'pending', attempts INTEGER NOT NULL DEFAULT 0,
            next_attempt INTEGER NOT NULL DEFAULT 0, discovery_truncated INTEGER NOT NULL DEFAULT 0, created INTEGER NOT NULL DEFAULT (unixepoch()));
            CREATE TABLE IF NOT EXISTS local_sitemap_run (job_id TEXT PRIMARY KEY REFERENCES jobs(id), evidence TEXT NOT NULL);
            CREATE TABLE IF NOT EXISTS local_robots_run (job_id TEXT PRIMARY KEY REFERENCES jobs(id), evidence TEXT NOT NULL);
            CREATE TABLE IF NOT EXISTS local_page_evidence (job_id TEXT NOT NULL REFERENCES jobs(id), url TEXT NOT NULL, evidence TEXT NOT NULL, PRIMARY KEY(job_id,url));
            CREATE TABLE IF NOT EXISTS local_evidence_usage (job_id TEXT PRIMARY KEY REFERENCES jobs(id), evidence_bytes INTEGER NOT NULL);
            CREATE TABLE IF NOT EXISTS frontier (job_id TEXT NOT NULL REFERENCES jobs(id), url TEXT NOT NULL,
            depth INTEGER NOT NULL, in_sitemap INTEGER NOT NULL, page TEXT, PRIMARY KEY(job_id,url));")
            .execute(&pool).await?;
        let columns = sqlx::query("PRAGMA table_info(frontier)")
            .fetch_all(&pool)
            .await?;
        if !columns
            .iter()
            .any(|r| r.get::<String, _>("name") == "resource")
        {
            sqlx::query("ALTER TABLE frontier ADD COLUMN resource INTEGER NOT NULL DEFAULT 0")
                .execute(&pool)
                .await?;
        }
        let store = Self(pool);
        store.ensure_execution_mode().await?;
        Ok(store)
    }
    pub async fn ensure_execution_mode(&self) -> Result<()> {
        let mut tx = self.0.begin_with("BEGIN IMMEDIATE").await?;
        let job_columns = sqlx::query("PRAGMA table_info(jobs)")
            .fetch_all(&mut *tx)
            .await?;
        if !job_columns
            .iter()
            .any(|r| r.get::<String, _>("name") == "execution_mode")
        {
            sqlx::query("ALTER TABLE jobs ADD COLUMN execution_mode TEXT")
                .execute(&mut *tx)
                .await?;
        }
        if !job_columns
            .iter()
            .any(|r| r.get::<String, _>("name") == "local_finalization")
        {
            sqlx::query("ALTER TABLE jobs ADD COLUMN local_finalization TEXT")
                .execute(&mut *tx)
                .await?;
        }
        if !job_columns
            .iter()
            .any(|r| r.get::<String, _>("name") == "capture_mode")
        {
            sqlx::query("ALTER TABLE jobs ADD COLUMN capture_mode TEXT")
                .execute(&mut *tx)
                .await?;
        }
        // `scan`: NULL is not from HTP, else `open` or `closed`.
        for (name, sql) in [
            (
                "active_seconds",
                "ALTER TABLE jobs ADD COLUMN active_seconds INTEGER NOT NULL DEFAULT 0",
            ),
            (
                "starts",
                "ALTER TABLE jobs ADD COLUMN starts INTEGER NOT NULL DEFAULT 0",
            ),
            ("scan", "ALTER TABLE jobs ADD COLUMN scan TEXT"),
            (
                "slow_answers",
                "ALTER TABLE jobs ADD COLUMN slow_answers INTEGER NOT NULL DEFAULT 0",
            ),
            ("closed_at", "ALTER TABLE jobs ADD COLUMN closed_at INTEGER"),
        ] {
            if !job_columns
                .iter()
                .any(|r| r.get::<String, _>("name") == name)
            {
                sqlx::query(sql).execute(&mut *tx).await?;
            }
        }
        tx.commit().await?;
        Ok(())
    }
    pub async fn recover(&self) -> Result<()> {
        sqlx::query("UPDATE jobs SET state='failed',error='ambiguous_pre_mode_job' WHERE execution_mode IS NULL AND state IN ('queued','running')")
            .execute(&self.0).await?;
        sqlx::query(
            "UPDATE jobs SET state='queued' WHERE state='running' AND execution_mode='standard'",
        )
        .execute(&self.0)
        .await?;
        sqlx::query(
            "UPDATE jobs SET state='local_only',local_finalization=CASE WHEN execution_mode='local' THEN 'interrupted' ELSE NULL END WHERE state IN ('local_queued','local_running')",
        )
        .execute(&self.0)
        .await?;
        Ok(())
    }
    pub async fn submit(&self, r: &CrawlRequest) -> Result<bool> {
        self.submit_mode(r, false, false).await
    }
    pub async fn submit_local(&self, r: &CrawlRequest) -> Result<bool> {
        self.submit_mode(r, true, false).await
    }
    /// Saves a scan that HTP handed out and marks it open. A job that already
    /// has this id and request is not crawled again: its outcome is kept, and a
    /// delivered report is queued to be sent once more.
    pub async fn submit_scan(&self, r: &CrawlRequest) -> Result<()> {
        self.submit_mode(r, false, true).await?;
        Ok(())
    }
    async fn submit_mode(&self, r: &CrawlRequest, local: bool, scan: bool) -> Result<bool> {
        r.validate()?;
        let id = r.request_id.to_string();
        let mut tx = self.0.begin_with("BEGIN IMMEDIATE").await?;
        if let Some((old, old_mode, old_report, old_delivery, old_hash)) = sqlx::query_as::<
            _,
            (
                String,
                Option<String>,
                Option<String>,
                String,
                Option<String>,
            ),
        >(
            "SELECT request,execution_mode,report,delivery_state,report_hash FROM jobs WHERE id=?",
        )
        .bind(&id)
        .fetch_optional(&mut *tx)
        .await?
        {
            ensure!(
                serde_json::from_str::<CrawlRequest>(&old)? == *r,
                RequestConflict("request_id conflict")
            );
            ensure!(
                !local
                    && (old_mode.as_deref() == Some("standard")
                        || (old_mode.is_none()
                            && (old_report.is_some()
                                || (old_delivery == "delivered" && old_hash.is_some())))),
                RequestConflict(
                    "request_id belongs to another or unknown execution mode; use a new request ID"
                )
            );
            if scan {
                // The right-hand sides all read the row as it was.
                sqlx::query("UPDATE jobs SET scan='open',
                    delivery_state=CASE WHEN delivery_state!='delivered' THEN delivery_state WHEN report IS NULL THEN 'rejected' ELSE 'pending' END,
                    error=CASE WHEN delivery_state='delivered' AND report IS NULL THEN 'report_unavailable' ELSE error END,
                    attempts=CASE WHEN delivery_state='delivered' THEN 0 ELSE attempts END,
                    slow_answers=CASE WHEN delivery_state='delivered' THEN 0 ELSE slow_answers END,
                    next_attempt=CASE WHEN delivery_state='delivered' THEN 0 ELSE next_attempt END
                    WHERE id=?")
                    .bind(&id)
                    .execute(&mut *tx)
                    .await?;
                tx.commit().await?;
            }
            return Ok(false);
        }
        let n:i64=sqlx::query_scalar("SELECT count(*) FROM jobs WHERE state IN ('queued','running','local_queued','local_running') OR (report IS NOT NULL AND delivery_state NOT IN ('delivered','rejected'))").fetch_one(&mut *tx).await?;
        ensure!(n < 100, "queue full");
        sqlx::query("INSERT INTO jobs(id,request,state,execution_mode,scan) VALUES(?,?,?,?,?)")
            .bind(&id)
            .bind(serde_json::to_string(r)?)
            .bind(if local { "local_queued" } else { "queued" })
            .bind(if local { "local" } else { "standard" })
            .bind(scan.then_some("open"))
            .execute(&mut *tx)
            .await?;
        sqlx::query("INSERT INTO frontier(job_id,url,depth,in_sitemap) VALUES(?,?,0,0)")
            .bind(&id)
            .bind(r.url.as_str())
            .execute(&mut *tx)
            .await?;
        tx.commit().await?;
        Ok(true)
    }
    /// Claims the oldest queued standard job. `mode` is written only when the job is
    /// claimed for the first time (`started_at IS NULL`); a recovered job keeps the
    /// mode it was first claimed with, so its evidence rows are never mixed.
    ///
    /// Every claim counts as a start until [`Self::release`] takes it back. An
    /// open scan is failed instead of claimed for a fifth start.
    pub async fn claim_with(&self, mode: CaptureMode) -> Result<Option<CrawlRequest>> {
        sqlx::query("UPDATE jobs SET state='failed',error=? WHERE state='queued' AND execution_mode='standard' AND scan='open' AND starts>=4")
            .bind(JobErrorCode::TooManyAttempts.as_str())
            .execute(&self.0)
            .await?;
        let value:Option<String>=sqlx::query_scalar("UPDATE jobs SET state='running', starts=starts+1, capture_mode=CASE WHEN started_at IS NULL THEN ? ELSE capture_mode END, started_at=coalesce(started_at,strftime('%Y-%m-%dT%H:%M:%fZ','now')) WHERE id=(SELECT id FROM jobs WHERE state='queued' AND execution_mode='standard' ORDER BY created,id LIMIT 1) RETURNING request")
            .bind(mode.as_str())
            .fetch_optional(&self.0)
            .await?;
        value
            .map(|v| serde_json::from_str(&v).map_err(Into::into))
            .transpose()
    }
    /// The stored capture mode. Jobs from before the column, and unknown text, read as `None`.
    pub async fn capture_mode(&self, id: &str) -> Result<CaptureMode> {
        let stored: Option<Option<String>> =
            sqlx::query_scalar("SELECT capture_mode FROM jobs WHERE id=?")
                .bind(id)
                .fetch_optional(&self.0)
                .await?;
        Ok(stored
            .flatten()
            .as_deref()
            .and_then(CaptureMode::parse)
            .unwrap_or(CaptureMode::None))
    }
    pub async fn claim(&self) -> Result<Option<CrawlRequest>> {
        self.claim_with(CaptureMode::None).await
    }
    /// Returns a running job to the queue after a clean stop, without counting
    /// the start.
    pub async fn release(&self, id: &str) -> Result<()> {
        sqlx::query(
            "UPDATE jobs SET state='queued',starts=max(starts-1,0) WHERE id=? AND state='running'",
        )
        .bind(id)
        .execute(&self.0)
        .await?;
        Ok(())
    }
    /// Whether the job is an HTP scan that is still open.
    pub async fn is_open_scan(&self, id: &str) -> Result<bool> {
        Ok(
            sqlx::query_scalar("SELECT coalesce(scan='open',0) FROM jobs WHERE id=?")
                .bind(id)
                .fetch_one(&self.0)
                .await?,
        )
    }
    /// The scan HTP is waiting for, if any.
    pub async fn open_scan(&self) -> Result<Option<(Uuid, ScanProgress)>> {
        let row = sqlx::query("SELECT id,state,delivery_state,error,report IS NOT NULL AS saved FROM jobs WHERE scan='open' ORDER BY created,id LIMIT 1")
            .fetch_optional(&self.0)
            .await?;
        row.map(|r| {
            let state: String = r.try_get("state")?;
            let delivery: String = r.try_get("delivery_state")?;
            let error: Option<String> = r.try_get("error")?;
            let failed = || {
                let code =
                    error.unwrap_or_else(|| JobErrorCode::CrawlInternalError.as_str().into());
                ScanProgress::Failed(code)
            };
            let progress = match delivery.as_str() {
                "delivered" => ScanProgress::Delivered,
                "rejected" => failed(),
                _ if state == "cancelled" => ScanProgress::Failed("stopped_by_operator".into()),
                _ if state == "failed" && !r.try_get::<bool, _>("saved")? => failed(),
                _ => ScanProgress::Working,
            };
            Ok((r.try_get::<String, _>("id")?.parse()?, progress))
        })
        .transpose()
    }
    /// HTP has the scan's outcome. Only for a scan that is
    /// [`ScanProgress::Delivered`] or [`ScanProgress::Failed`].
    pub async fn close_scan(&self, id: &str) -> Result<()> {
        sqlx::query(
            "UPDATE jobs SET scan='closed',closed_at=unixepoch() WHERE id=? AND scan IS NOT NULL",
        )
        .bind(id)
        .execute(&self.0)
        .await?;
        Ok(())
    }
    /// HTP no longer wants the scan: cancels its crawl and withholds an unsent
    /// report for good. One statement, so no send or crawl sees half of it.
    pub async fn stop_scan(&self, id: &str) -> Result<()> {
        sqlx::query("UPDATE jobs SET scan='closed',closed_at=unixepoch(),
            state=CASE WHEN state IN ('queued','running') THEN 'cancelled' ELSE state END,
            delivery_state=CASE WHEN report IS NOT NULL AND delivery_state='pending' THEN 'rejected' ELSE delivery_state END,
            error=CASE WHEN report IS NOT NULL AND delivery_state='pending' THEN 'stopped_by_operator' ELSE error END
            WHERE id=? AND scan IS NOT NULL")
            .bind(id)
            .execute(&self.0)
            .await?;
        Ok(())
    }
    /// True when there is nothing to finish before asking HTP for another scan:
    /// no queued or running job, no unsent report and no open scan. A closed
    /// scan's report is never sent, so it does not count.
    pub async fn idle(&self) -> Result<bool> {
        Ok(sqlx::query_scalar("SELECT NOT EXISTS(SELECT 1 FROM jobs WHERE state IN ('queued','running','local_queued','local_running') OR scan='open' OR (scan IS NULL AND report IS NOT NULL AND delivery_state NOT IN ('delivered','rejected')))")
            .fetch_one(&self.0)
            .await?)
    }
    /// Crawl time used by this job so far; time offline is not counted.
    pub async fn active_seconds(&self, id: &str) -> Result<u64> {
        let seconds: i64 = sqlx::query_scalar("SELECT active_seconds FROM jobs WHERE id=?")
            .bind(id)
            .fetch_one(&self.0)
            .await?;
        Ok(u64::try_from(seconds)?)
    }
    pub async fn set_active_seconds(&self, id: &str, seconds: u64) -> Result<()> {
        sqlx::query("UPDATE jobs SET active_seconds=? WHERE id=?")
            .bind(i64::try_from(seconds)?)
            .bind(id)
            .execute(&self.0)
            .await?;
        Ok(())
    }
    pub async fn claim_local(&self, id: &str) -> Result<Option<CrawlRequest>> {
        let value: Option<String> = sqlx::query_scalar("UPDATE jobs SET state='local_running', started_at=coalesce(started_at,strftime('%Y-%m-%dT%H:%M:%fZ','now')) WHERE id=? AND state='local_queued' AND execution_mode='local' RETURNING request")
            .bind(id)
            .fetch_optional(&self.0)
            .await?;
        value
            .map(|v| serde_json::from_str(&v).map_err(Into::into))
            .transpose()
    }
    pub async fn cancelled(&self, id: &str) -> Result<bool> {
        Ok(
            sqlx::query_scalar::<_, String>("SELECT state FROM jobs WHERE id=?")
                .bind(id)
                .fetch_one(&self.0)
                .await?
                == "cancelled",
        )
    }
    pub async fn cancel(&self, id: &str) -> Result<bool> {
        Ok(sqlx::query(
            "UPDATE jobs SET state='cancelled' WHERE id=? AND state IN ('queued','running','local_queued','local_running')",
        )
        .bind(id)
        .execute(&self.0)
        .await?
        .rows_affected()
            > 0)
    }
    pub async fn discover(
        &self,
        id: &str,
        url: &str,
        depth: usize,
        sitemap: bool,
        cap: usize,
    ) -> Result<()> {
        self.discover_kind(id, url, depth, sitemap, cap, false)
            .await
    }
    #[allow(clippy::too_many_arguments)]
    pub async fn discover_kind(
        &self,
        id: &str,
        url: &str,
        depth: usize,
        sitemap: bool,
        cap: usize,
        resource: bool,
    ) -> Result<()> {
        sqlx::query("INSERT OR IGNORE INTO frontier(job_id,url,depth,in_sitemap,resource) SELECT ?,?,?,?,? WHERE (SELECT count(*) FROM frontier WHERE job_id=?) < ?")
            .bind(id).bind(url).bind(i64::try_from(depth)?).bind(sitemap).bind(resource).bind(id).bind(i64::try_from(cap)?).execute(&self.0).await?;
        sqlx::query("UPDATE jobs SET discovery_truncated=1 WHERE id=? AND NOT EXISTS(SELECT 1 FROM frontier WHERE job_id=? AND url=?)")
            .bind(id).bind(id).bind(url).execute(&self.0).await?;
        sqlx::query("UPDATE frontier SET in_sitemap=max(in_sitemap,?),resource=CASE WHEN page IS NULL THEN min(resource,?) ELSE resource END WHERE job_id=? AND url=?")
            .bind(sitemap).bind(resource).bind(id).bind(url).execute(&self.0).await?;
        Ok(())
    }
    pub async fn next_budgeted(
        &self,
        id: &str,
        pages: bool,
        resources: bool,
    ) -> Result<Option<(String, usize, bool, bool)>> {
        let row=sqlx::query("SELECT url,depth,in_sitemap,resource FROM frontier WHERE job_id=? AND page IS NULL AND ((resource=0 AND ?) OR (resource=1 AND ?)) ORDER BY resource,depth,url LIMIT 1")
            .bind(id).bind(pages).bind(resources).fetch_optional(&self.0).await?;
        row.map(|r| {
            Ok((
                r.try_get("url")?,
                usize::try_from(r.try_get::<i64, _>("depth")?)?,
                r.try_get("in_sitemap")?,
                r.try_get("resource")?,
            ))
        })
        .transpose()
    }
    pub async fn discovery_truncated(&self, id: &str) -> Result<bool> {
        Ok(
            sqlx::query_scalar("SELECT discovery_truncated FROM jobs WHERE id=?")
                .bind(id)
                .fetch_one(&self.0)
                .await?,
        )
    }
    pub async fn next(&self, id: &str) -> Result<Option<(String, usize, bool)>> {
        let row=sqlx::query("SELECT url,depth,in_sitemap FROM frontier WHERE job_id=? AND page IS NULL ORDER BY depth,url LIMIT 1").bind(id).fetch_optional(&self.0).await?;
        row.map(|r| {
            Ok((
                r.try_get("url")?,
                usize::try_from(r.try_get::<i64, _>("depth")?)?,
                r.try_get("in_sitemap")?,
            ))
        })
        .transpose()
    }
    pub async fn save_page(&self, id: &str, p: &crate::model::Page) -> Result<()> {
        sqlx::query("UPDATE frontier SET page=? WHERE job_id=? AND url=?")
            .bind(serde_json::to_string(p)?)
            .bind(id)
            .bind(&p.url)
            .execute(&self.0)
            .await?;
        Ok(())
    }
    pub(crate) async fn require_local_running(&self, request: &CrawlRequest) -> Result<()> {
        let stored: Option<String> = sqlx::query_scalar("SELECT request FROM jobs WHERE id=? AND execution_mode='local' AND state='local_running'").bind(request.request_id.to_string()).fetch_optional(&self.0).await?;
        ensure!(
            stored
                .as_deref()
                .map(serde_json::from_str::<CrawlRequest>)
                .transpose()?
                .as_ref()
                == Some(request),
            "job is not the claimed local request"
        );
        Ok(())
    }
    /// Replace the bounded discovery snapshot while the local job is running.
    pub(crate) async fn record_local_sitemap(
        &self,
        id: &str,
        run: &crate::sitemap_evidence::LocalRun,
    ) -> Result<()> {
        let value = serde_json::to_string(run)?;
        ensure!(
            value.len() <= 2 * 1024 * 1024,
            "sitemap evidence exceeds limit"
        );
        let mut tx = self.0.begin_with("BEGIN IMMEDIATE").await?;
        let gate = ensure_capture_running(&mut tx, id).await?;
        if gate == CaptureGate::Cancelled {
            return Ok(());
        }
        let existing: Option<String> =
            sqlx::query_scalar("SELECT evidence FROM local_sitemap_run WHERE job_id=?")
                .bind(id)
                .fetch_optional(&mut *tx)
                .await?;
        if let Some(old) = existing {
            if old == value || run.state == "in_progress" {
                tx.commit().await?;
                return Ok(());
            }
            let old: crate::sitemap_evidence::LocalRun = serde_json::from_str(&old)?;
            // A resumed wire2 job discovers again, and the sitemap may have changed
            // since the crash: the last finished run wins. Local jobs never resume.
            ensure!(
                gate == CaptureGate::Wire2
                    || (old.state == "in_progress" && run.state != "in_progress"),
                "sitemap evidence replay differs"
            );
        }
        sqlx::query("INSERT INTO local_sitemap_run(job_id,evidence) VALUES(?,?) ON CONFLICT(job_id) DO UPDATE SET evidence=excluded.evidence")
            .bind(id).bind(value).execute(&mut *tx).await?;
        tx.commit().await?;
        Ok(())
    }
    /// Persist bounded origin outcomes even if no page is checkpointed. Serialized with cancellation.
    pub(crate) async fn record_local_robots(
        &self,
        id: &str,
        origin: &str,
        source: &str,
    ) -> Result<()> {
        let mut tx = self.0.begin_with("BEGIN IMMEDIATE").await?;
        if ensure_capture_running(&mut tx, id).await? == CaptureGate::Cancelled {
            return Ok(());
        }
        let existing: Option<String> =
            sqlx::query_scalar("SELECT evidence FROM local_robots_run WHERE job_id=?")
                .bind(id)
                .fetch_optional(&mut *tx)
                .await?;
        let mut value = match existing {
            Some(s) => serde_json::from_str::<serde_json::Value>(&s)?,
            None => serde_json::json!({"version":1,"origins":[],"omitted_origins":0}),
        };
        let origins = value["origins"]
            .as_array_mut()
            .context("invalid robots run evidence")?;
        if origins
            .iter()
            .any(|o| o["origin"] == origin && o["source"] == source)
        {
            // A resumed job records the same outcome again.
            tx.commit().await?;
            return Ok(());
        }
        if origins.len() < 32 && origin.len() <= 1024 {
            origins.push(serde_json::json!({"origin":origin,"source":source}));
        } else {
            let omitted = value["omitted_origins"]
                .as_u64()
                .unwrap_or(0)
                .saturating_add(1);
            value["omitted_origins"] = omitted.into();
        }
        sqlx::query("INSERT INTO local_robots_run(job_id,evidence) VALUES(?,?) ON CONFLICT(job_id) DO UPDATE SET evidence=excluded.evidence").bind(id).bind(serde_json::to_string(&value)?).execute(&mut *tx).await?;
        tx.commit().await?;
        Ok(())
    }
    /// Same as `checkpoint_local`, for a standard job first claimed with `capture_mode='wire2'`.
    pub(crate) async fn checkpoint_capture(
        &self,
        id: &str,
        page: &crate::model::Page,
        evidence: &serde_json::Value,
    ) -> Result<()> {
        self.checkpoint_local(id, page, evidence).await
    }
    /// Atomically persist a local page and its fixed collector set. Replays must match bytes.
    /// The job must be a running local job or a running `wire2` standard job.
    pub(crate) async fn checkpoint_local(
        &self,
        id: &str,
        page: &crate::model::Page,
        evidence: &serde_json::Value,
    ) -> Result<()> {
        let page_bytes = serde_json::to_string(page)?;
        let input_bytes = serde_json::to_string(evidence)?;
        let input_hash = digest(input_bytes.as_bytes());
        let mut evidence_bytes = serde_json::to_string(
            &serde_json::json!({"input_hash": input_hash, "capture": evidence}),
        )?;
        ensure!(
            crate::local_checkpoint::url_identity_matches(evidence, &page.url),
            "evidence URL mismatch"
        );
        let mut tx = self.0.begin_with("BEGIN IMMEDIATE").await?;
        if ensure_capture_running(&mut tx, id).await? == CaptureGate::Cancelled {
            return Ok(());
        }
        let existing: Option<FrontierCheckpoint> = sqlx::query_as("SELECT f.page,e.evidence,f.depth,f.in_sitemap,f.resource FROM frontier f LEFT JOIN local_page_evidence e ON e.job_id=f.job_id AND e.url=f.url WHERE f.job_id=? AND f.url=?").bind(id).bind(&page.url).fetch_optional(&mut *tx).await?;
        let (old_page, old_evidence, depth, in_sitemap, resource) =
            existing.context("page is not in frontier")?;
        if old_page.is_some() || old_evidence.is_some() {
            ensure!(
                old_page.as_deref() == Some(page_bytes.as_str())
                    && old_evidence
                        .as_deref()
                        .and_then(|v| serde_json::from_str::<serde_json::Value>(v).ok())
                        .and_then(|v| v
                            .get("input_hash")
                            .and_then(serde_json::Value::as_str)
                            .map(str::to_owned))
                        .as_deref()
                        == Some(input_hash.as_str()),
                "checkpoint replay conflict"
            );
            tx.commit().await?;
            return Ok(());
        }
        ensure!(
            i64::try_from(page.depth)? == depth
                && page.in_sitemap == in_sitemap
                && page.is_resource == resource,
            "page metadata differs from frontier"
        );
        let used: Option<i64> =
            sqlx::query_scalar("SELECT evidence_bytes FROM local_evidence_usage WHERE job_id=?")
                .bind(id)
                .fetch_optional(&mut *tx)
                .await?;
        let used = if let Some(used) = used {
            used
        } else {
            // Older stores have no counter. Initialize it once without rewriting evidence.
            let used: i64 = sqlx::query_scalar("SELECT coalesce(sum(length(CAST(evidence AS BLOB))),0) FROM local_page_evidence WHERE job_id=?").bind(id).fetch_one(&mut *tx).await?;
            sqlx::query("INSERT INTO local_evidence_usage(job_id,evidence_bytes) VALUES(?,?)")
                .bind(id)
                .bind(used)
                .execute(&mut *tx)
                .await?;
            used
        };
        // Reserve room for one bounded omission record per permitted page/resource.
        if used
            .checked_add(i64::try_from(evidence_bytes.len())?)
            .context("evidence byte count overflow")?
            > 16 * 1024 * 1024
        {
            evidence_bytes = serde_json::to_string(
                &serde_json::json!({"input_hash": input_hash, "capture": crate::local_checkpoint::budget_omission(&page.url)}),
            )?;
        }
        sqlx::query("UPDATE frontier SET page=? WHERE job_id=? AND url=? AND page IS NULL")
            .bind(&page_bytes)
            .bind(id)
            .bind(&page.url)
            .execute(&mut *tx)
            .await?;
        sqlx::query("INSERT INTO local_page_evidence(job_id,url,evidence) VALUES(?,?,?)")
            .bind(id)
            .bind(&page.url)
            .bind(&evidence_bytes)
            .execute(&mut *tx)
            .await?;
        let total = used
            .checked_add(i64::try_from(evidence_bytes.len())?)
            .context("evidence byte count overflow")?;
        sqlx::query("UPDATE local_evidence_usage SET evidence_bytes=? WHERE job_id=?")
            .bind(total)
            .bind(id)
            .execute(&mut *tx)
            .await?;
        tx.commit().await?;
        Ok(())
    }
    pub async fn pages(&self, id: &str) -> Result<Vec<crate::model::Page>> {
        let rows=sqlx::query("SELECT page,in_sitemap FROM frontier WHERE job_id=? AND page IS NOT NULL ORDER BY depth,url").bind(id).fetch_all(&self.0).await?;
        rows.into_iter()
            .map(|r| {
                let mut p: crate::model::Page =
                    serde_json::from_str(&r.try_get::<String, _>("page")?)?;
                p.in_sitemap = r.try_get("in_sitemap")?;
                Ok(p)
            })
            .collect()
    }
    pub async fn started(&self, id: &str) -> Result<String> {
        Ok(sqlx::query_scalar("SELECT started_at FROM jobs WHERE id=?")
            .bind(id)
            .fetch_one(&self.0)
            .await?)
    }
    pub async fn finish(&self, r: &Report) -> Result<()> {
        ensure!(
            matches!(r.schema_version, 1 | 2),
            "unsupported or local-only schema cannot be persisted for delivery"
        );
        let mode: Option<String> = sqlx::query_scalar("SELECT execution_mode FROM jobs WHERE id=?")
            .bind(r.request.request_id.to_string())
            .fetch_optional(&self.0)
            .await?
            .flatten();
        ensure!(
            mode.as_deref() == Some("standard"),
            "local or ambiguous job cannot be persisted for delivery"
        );
        let body = serde_json::to_string(r)?;
        if body.len() > 16 * 1024 * 1024 {
            return Err(ReportTooLarge.into());
        }
        let updated = sqlx::query("UPDATE jobs SET report=?,report_hash=?,state=? WHERE id=? AND state='running' AND execution_mode='standard' AND report IS NULL")
            .bind(&body)
            .bind(digest(body.as_bytes()))
            .bind(&r.outcome)
            .bind(r.request.request_id.to_string())
            .execute(&self.0)
            .await?.rows_affected();
        ensure!(updated == 1, "job is not running or already finalized");
        Ok(())
    }
    /// Persist already-serialised schema-4 bytes exactly as generated. The stored
    /// text and `report_hash` are the delivered bytes and their digest; nothing
    /// is re-serialised. `finish` stays the only path for schema 1/2.
    pub async fn finish_bytes(&self, id: &str, outcome: &str, bytes: &[u8]) -> Result<()> {
        ensure!(
            bytes.len() <= crate::delivery::HTP_MAX_REPORT_BYTES,
            ReportTooLarge
        );
        let header: serde_json::Value = serde_json::from_slice(bytes)?;
        ensure!(
            header
                .get("schema_version")
                .and_then(serde_json::Value::as_u64)
                == Some(4)
                && header
                    .pointer("/request/request_id")
                    .and_then(serde_json::Value::as_str)
                    == Some(id),
            "finish_bytes persists only schema-4 bytes of this job"
        );
        ensure!(
            header
                .pointer("/evidence_contract/version")
                .and_then(serde_json::Value::as_u64)
                == Some(1),
            "finish_bytes requires the schema-4 evidence contract (version 1)"
        );
        ensure!(
            header
                .get("finding_coverage")
                .is_some_and(serde_json::Value::is_object),
            "finish_bytes requires the schema-4 finding_coverage extension"
        );
        let body = std::str::from_utf8(bytes)?;
        let mode: Option<String> = sqlx::query_scalar("SELECT execution_mode FROM jobs WHERE id=?")
            .bind(id)
            .fetch_optional(&self.0)
            .await?
            .flatten();
        ensure!(
            mode.as_deref() == Some("standard"),
            "local or ambiguous job cannot be persisted for delivery"
        );
        let updated = sqlx::query("UPDATE jobs SET report=?,report_hash=?,state=? WHERE id=? AND state='running' AND execution_mode='standard' AND report IS NULL")
            .bind(body)
            .bind(digest(bytes))
            .bind(outcome)
            .bind(id)
            .execute(&self.0)
            .await?.rows_affected();
        ensure!(updated == 1, "job is not running or already finalized");
        Ok(())
    }
    pub async fn finish_local_only(&self, id: &str) -> Result<()> {
        let updated = sqlx::query(
            "UPDATE jobs SET state='local_only',error=NULL,local_finalization='completed' WHERE id=? AND state='local_running' AND execution_mode='local'",
        )
        .bind(id)
        .execute(&self.0)
        .await?.rows_affected();
        ensure!(updated == 1, "local job was not running at finalization");
        Ok(())
    }
    /// Fails a running job with the untyped fallback code. Prefer [`Self::fail_with`].
    pub async fn fail(&self, id: &str) -> Result<()> {
        self.fail_with(id, JobErrorCode::CrawlInternalError).await
    }
    /// Fails a running job and stores `code` in `jobs.error`. The code set is
    /// fixed by [`JobErrorCode`], so the stored text can only be one of them.
    pub async fn fail_with(&self, id: &str, code: JobErrorCode) -> Result<()> {
        sqlx::query("UPDATE jobs SET state='failed',error=? WHERE id=? AND state IN ('running','local_running')")
            .bind(code.as_str())
            .bind(id)
            .execute(&self.0)
            .await?;
        Ok(())
    }
    pub async fn view(&self, id: &str) -> Result<Option<JobView>> {
        let row = sqlx::query("SELECT state,delivery_state,attempts,error FROM jobs WHERE id=?")
            .bind(id)
            .fetch_optional(&self.0)
            .await?;
        row.map(|r| {
            Ok(JobView {
                request_id: id.into(),
                state: r.try_get("state")?,
                delivery_state: r.try_get("delivery_state")?,
                attempts: r.try_get("attempts")?,
                error: r.try_get("error")?,
            })
        })
        .transpose()
    }
    pub async fn report(&self, id: &str) -> Result<Option<String>> {
        Ok(
            sqlx::query_scalar::<_, Option<String>>("SELECT report FROM jobs WHERE id=?")
                .bind(id)
                .fetch_optional(&self.0)
                .await?
                .flatten(),
        )
    }
    pub async fn pending(&self) -> Result<Option<(String, String, String, i64)>> {
        // Pick the id first: the ORDER BY sorter then carries only the key, never the
        // multi-megabyte report, so it cannot outgrow its memory budget and spill.
        // A scan that is closed or cancelled is never sent.
        let Some(id): Option<String> = sqlx::query_scalar("SELECT id FROM jobs WHERE report IS NOT NULL AND (execution_mode='standard' OR execution_mode IS NULL) AND delivery_state='pending' AND next_attempt<=unixepoch() AND (scan IS NULL OR (scan='open' AND state!='cancelled')) ORDER BY created,id LIMIT 1").fetch_optional(&self.0).await? else {
            return Ok(None);
        };
        let row = sqlx::query("SELECT id,report,report_hash,attempts FROM jobs WHERE id=? AND report IS NOT NULL AND delivery_state='pending' AND (scan IS NULL OR (scan='open' AND state!='cancelled'))")
            .bind(&id)
            .fetch_optional(&self.0)
            .await?;
        row.map(|r| {
            Ok((
                r.try_get("id")?,
                r.try_get("report")?,
                r.try_get("report_hash")?,
                r.try_get("attempts")?,
            ))
        })
        .transpose()
    }
    pub async fn delivered(&self, id: &str, sha: &str) -> Result<()> {
        let n = sqlx::query(
            "UPDATE jobs SET delivery_state='delivered',error=NULL WHERE id=? AND report_hash=?",
        )
        .bind(id)
        .bind(sha)
        .execute(&self.0)
        .await?
        .rows_affected();
        ensure!(n == 1, "delivery hash mismatch");
        Ok(())
    }
    pub async fn delivery_too_large(&self, id: &str, sha: &str) -> Result<()> {
        self.delivery_rejected(id, sha, "htp_report_limit").await
    }
    /// Terminal receiver rejection. `error` is one of a fixed set of codes.
    pub async fn delivery_rejected(&self, id: &str, sha: &str, error: &str) -> Result<()> {
        let n = sqlx::query("UPDATE jobs SET delivery_state='rejected',error=?,attempts=attempts+1 WHERE id=? AND report_hash=? AND delivery_state='pending'")
            .bind(error)
            .bind(id)
            .bind(sha)
            .execute(&self.0)
            .await?
            .rows_affected();
        // A scan stopped while its report was in flight is already settled.
        let settled = n == 0
            && sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM jobs WHERE id=? AND report_hash=? AND scan IS NOT NULL AND delivery_state='rejected')")
                .bind(id)
                .bind(sha)
                .fetch_one(&self.0)
                .await?;
        ensure!(n == 1 || settled, "delivery state or hash mismatch");
        Ok(())
    }
    /// Schedules another send. When this failure instead gave up an HTP scan's
    /// report, returns the error code that was saved: `htp_delivery_expired`.
    pub async fn retry(&self, id: &str, attempt: i64) -> Result<Option<String>> {
        self.send_again(id, attempt, false).await
    }
    /// Like [`Self::retry`], for an answer that HTP was reached but took too long
    /// over the report. The code is `report_upload_timeout` when this was the last
    /// such answer allowed, and `htp_delivery_expired` when it was only the last
    /// failure allowed.
    pub async fn retry_too_slow(&self, id: &str, attempt: i64) -> Result<Option<String>> {
        self.send_again(id, attempt, true).await
    }
    async fn send_again(&self, id: &str, attempt: i64, too_slow: bool) -> Result<Option<String>> {
        let seconds = 30_i64
            .saturating_mul(2_i64.saturating_pow(u32::try_from(attempt.min(7))?))
            .min(3600);
        // The right-hand sides all read the row as it was. A scan that was stopped
        // during the send is left as the stop wrote it.
        let saved: Option<(String, String)> = sqlx::query_as("UPDATE jobs SET attempts=attempts+1,next_attempt=unixepoch()+?1,
            slow_answers=slow_answers+CASE WHEN scan IS NOT NULL THEN ?4 ELSE 0 END,
            delivery_state=CASE WHEN scan IS NOT NULL AND (attempts+1>=?2 OR slow_answers+?4>=?5) THEN 'rejected' ELSE delivery_state END,
            error=CASE WHEN scan IS NOT NULL AND slow_answers+?4>=?5 THEN 'report_upload_timeout'
                WHEN scan IS NOT NULL AND attempts+1>=?2 THEN 'htp_delivery_expired' ELSE 'htp_delivery_failed' END
            WHERE id=?3 AND (scan IS NULL OR delivery_state='pending') RETURNING delivery_state,error")
            .bind(seconds)
            .bind(MAX_SCAN_DELIVERY_ATTEMPTS)
            .bind(id)
            .bind(i64::from(too_slow))
            .bind(MAX_SCAN_SLOW_ANSWERS)
            .fetch_optional(&self.0)
            .await?;
        Ok(saved.and_then(|(delivery, code)| (delivery == "rejected").then_some(code)))
    }
    pub async fn prune(&self) -> Result<()> {
        // Never expire pending deliveries. Keep compact idempotency tombstones indefinitely.
        // An open scan keeps everything until HTP has its outcome.
        // Evidence rows go with the frontier rows of the same jobs.
        for sql in [
            expired!(
                "DELETE FROM local_page_evidence WHERE job_id IN (SELECT id FROM jobs WHERE execution_mode='standard' AND ",
                ")"
            ),
            expired!(
                "DELETE FROM local_sitemap_run WHERE job_id IN (SELECT id FROM jobs WHERE execution_mode='standard' AND ",
                ")"
            ),
            expired!(
                "DELETE FROM local_robots_run WHERE job_id IN (SELECT id FROM jobs WHERE execution_mode='standard' AND ",
                ")"
            ),
            expired!(
                "DELETE FROM local_evidence_usage WHERE job_id IN (SELECT id FROM jobs WHERE execution_mode='standard' AND ",
                ")"
            ),
            expired!(
                "DELETE FROM frontier WHERE job_id IN (SELECT id FROM jobs WHERE ",
                ")"
            ),
            expired!("UPDATE jobs SET report=NULL WHERE ", ""),
        ] {
            sqlx::query(sql).execute(&self.0).await?;
        }
        Ok(())
    }
    pub async fn ping(&self) -> Result<()> {
        sqlx::query("SELECT 1")
            .execute(&self.0)
            .await
            .context("database unavailable")?;
        Ok(())
    }
}

#[cfg(test)]
mod local_checkpoint_tests {
    use super::*;
    use crate::local_checkpoint;

    #[tokio::test]
    async fn robots_run_is_bounded_and_cancel_serializes() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let store = Store::open(dir.path().join("robots.sqlite").to_str().unwrap()).await?;
        let report: Report =
            serde_json::from_str(include_str!("../fixtures/contracts/legacy.json"))?;
        let mut request = report.request;
        request.request_id = uuid::Uuid::new_v4();
        let id = request.request_id.to_string();
        store.submit_local(&request).await?;
        store.claim_local(&id).await?.unwrap();
        for n in 0..34 {
            store
                .record_local_robots(&id, &format!("https://{n}.example"), "robots_txt")
                .await?;
        }
        let raw: String =
            sqlx::query_scalar("SELECT evidence FROM local_robots_run WHERE job_id=?")
                .bind(&id)
                .fetch_one(&store.0)
                .await?;
        let value: serde_json::Value = serde_json::from_str(&raw)?;
        assert_eq!(value["origins"].as_array().unwrap().len(), 32);
        assert_eq!(value["omitted_origins"], 2);
        let (record, cancel) = tokio::join!(
            store.record_local_robots(&id, "https://last.example", "unavailable"),
            store.cancel(&id)
        );
        assert!(cancel?);
        let raw: String =
            sqlx::query_scalar("SELECT evidence FROM local_robots_run WHERE job_id=?")
                .bind(&id)
                .fetch_one(&store.0)
                .await?;
        let value: serde_json::Value = serde_json::from_str(&raw)?;
        assert_eq!(value["omitted_origins"], if record.is_ok() { 3 } else { 2 });
        assert!(
            store
                .record_local_robots(&id, "https://late.example", "unavailable")
                .await
                .is_err()
        );
        Ok(())
    }

    #[tokio::test]
    async fn cancellation_and_checkpoint_serialize() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let store = Store::open(dir.path().join("race.sqlite").to_str().unwrap()).await?;
        let report: Report =
            serde_json::from_str(include_str!("../fixtures/contracts/legacy.json"))?;
        let mut request = report.request;
        request.request_id = uuid::Uuid::new_v4();
        let id = request.request_id.to_string();
        store.submit_local(&request).await?;
        store.claim_local(&id).await?.unwrap();
        let page = crate::model::Page {
            url: request.url.to_string(),
            ..Default::default()
        };
        let evidence = local_checkpoint::capture(&request.url, &page, None);
        let (checkpoint, cancel) = tokio::join!(
            store.checkpoint_local(&id, &page, &evidence),
            store.cancel(&id)
        );
        assert!(cancel?);
        let pages = store.pages(&id).await?;
        let count: i64 =
            sqlx::query_scalar("SELECT count(*) FROM local_page_evidence WHERE job_id=?")
                .bind(&id)
                .fetch_one(&store.0)
                .await?;
        assert_eq!(pages.len(), usize::from(checkpoint.is_ok()));
        assert_eq!(count, i64::from(checkpoint.is_ok()));
        assert!(store.cancelled(&id).await?);
        assert!(store.checkpoint_local(&id, &page, &evidence).await.is_err());
        Ok(())
    }

    #[tokio::test]
    async fn sitemap_snapshot_replay_and_cancel_are_serialized() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let store = Store::open(dir.path().join("sitemap.sqlite").to_str().unwrap()).await?;
        let report: Report =
            serde_json::from_str(include_str!("../fixtures/contracts/legacy.json"))?;
        let mut request = report.request;
        request.request_id = uuid::Uuid::new_v4();
        let id = request.request_id.to_string();
        store.submit_local(&request).await?;
        store.claim_local(&id).await?.unwrap();
        let mut run = crate::sitemap_evidence::LocalRun::new(&[]);
        store.record_local_sitemap(&id, &run).await?;
        store.record_local_sitemap(&id, &run).await?;
        let source = url::Url::parse("https://example.com/map.xml")?;
        run.source(&source, "fetched", Some(200), Some(b"<urlset></urlset>"));
        run.state = "complete".into();
        run.discovery_state = "complete".into();
        store.record_local_sitemap(&id, &run).await?;
        store.record_local_sitemap(&id, &run).await?;
        let mut different = run.clone();
        different.sources[0].body_sha256 = Some("different".into());
        assert!(store.record_local_sitemap(&id, &different).await.is_err());
        run.state = "partial".into();
        assert!(store.record_local_sitemap(&id, &run).await.is_err());
        assert!(store.cancel(&id).await?);
        assert!(store.record_local_sitemap(&id, &run).await.is_err());
        let stored: String =
            sqlx::query_scalar("SELECT evidence FROM local_sitemap_run WHERE job_id=?")
                .bind(id)
                .fetch_one(&store.0)
                .await?;
        assert_eq!(
            serde_json::from_str::<crate::sitemap_evidence::LocalRun>(&stored)?.state,
            "complete"
        );
        Ok(())
    }

    #[tokio::test]
    async fn finalization_and_cancel_have_observable_winner() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let store = Store::open(dir.path().join("finish.sqlite").to_str().unwrap()).await?;
        let report: Report =
            serde_json::from_str(include_str!("../fixtures/contracts/legacy.json"))?;
        let mut request = report.request;
        request.request_id = uuid::Uuid::new_v4();
        let id = request.request_id.to_string();
        store.submit_local(&request).await?;
        store.claim_local(&id).await?.unwrap();
        let (finish, cancel) = tokio::join!(store.finish_local_only(&id), store.cancel(&id));
        let cancelled = cancel?;
        assert_ne!(finish.is_ok(), cancelled);
        assert_eq!(
            store.view(&id).await?.unwrap().state,
            if cancelled { "cancelled" } else { "local_only" }
        );
        assert!(store.finish_local_only(&id).await.is_err());
        store.recover().await?;
        let origin: Option<String> =
            sqlx::query_scalar("SELECT local_finalization FROM jobs WHERE id=?")
                .bind(&id)
                .fetch_one(&store.0)
                .await?;
        assert_eq!(
            origin.as_deref(),
            if cancelled { None } else { Some("completed") }
        );
        Ok(())
    }

    #[tokio::test]
    async fn finalization_and_recovery_have_one_origin() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let store = Store::open(dir.path().join("race.sqlite").to_str().unwrap()).await?;
        let report: Report =
            serde_json::from_str(include_str!("../fixtures/contracts/legacy.json"))?;
        let id = report.request.request_id.to_string();
        store.submit_local(&report.request).await?;
        store.claim_local(&id).await?.unwrap();
        let (finish, recovery) = tokio::join!(store.finish_local_only(&id), store.recover());
        recovery?;
        let origin: String = sqlx::query_scalar("SELECT local_finalization FROM jobs WHERE id=?")
            .bind(&id)
            .fetch_one(&store.0)
            .await?;
        assert_eq!(
            origin,
            if finish.is_ok() {
                "completed"
            } else {
                "interrupted"
            }
        );
        store.recover().await?;
        assert!(store.finish_local_only(&id).await.is_err());
        let after: String = sqlx::query_scalar("SELECT local_finalization FROM jobs WHERE id=?")
            .bind(&id)
            .fetch_one(&store.0)
            .await?;
        assert_eq!(after, origin);
        Ok(())
    }

    #[tokio::test]
    async fn run_budget_records_omissions_and_replays() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let store = Store::open(dir.path().join("budget.sqlite").to_str().unwrap()).await?;
        let report: Report =
            serde_json::from_str(include_str!("../fixtures/contracts/legacy.json"))?;
        let mut request = report.request;
        request.request_id = uuid::Uuid::new_v4();
        let id = request.request_id.to_string();
        store.submit_local(&request).await?;
        store.claim_local(&id).await?.unwrap();
        sqlx::query("INSERT INTO local_page_evidence(job_id,url,evidence) VALUES(?,?,?)")
            .bind(&id)
            .bind("budget-sentinel")
            .bind("x".repeat(16 * 1024 * 1024))
            .execute(&store.0)
            .await?;
        let page = crate::model::Page {
            url: request.url.to_string(),
            ..Default::default()
        };
        let evidence = local_checkpoint::capture(&request.url, &page, None);
        store.checkpoint_local(&id, &page, &evidence).await?;
        let before: i64 =
            sqlx::query_scalar("SELECT evidence_bytes FROM local_evidence_usage WHERE job_id=?")
                .bind(&id)
                .fetch_one(&store.0)
                .await?;
        store.checkpoint_local(&id, &page, &evidence).await?;
        let after: i64 =
            sqlx::query_scalar("SELECT evidence_bytes FROM local_evidence_usage WHERE job_id=?")
                .bind(&id)
                .fetch_one(&store.0)
                .await?;
        assert_eq!(before, after);
        let actual: i64 = sqlx::query_scalar(
            "SELECT sum(length(CAST(evidence AS BLOB))) FROM local_page_evidence WHERE job_id=?",
        )
        .bind(&id)
        .fetch_one(&store.0)
        .await?;
        assert_eq!(after, actual);
        let stored: String =
            sqlx::query_scalar("SELECT evidence FROM local_page_evidence WHERE job_id=? AND url=?")
                .bind(&id)
                .bind(&page.url)
                .fetch_one(&store.0)
                .await?;
        let stored: serde_json::Value = serde_json::from_str(&stored)?;
        assert_eq!(
            stored["capture"]["collectors"][0]["reason"],
            "run_byte_limit"
        );
        let next_url = request.url.join("/second")?;
        store.discover(&id, next_url.as_str(), 1, false, 10).await?;
        let next_page = crate::model::Page {
            url: next_url.to_string(),
            depth: 1,
            ..Default::default()
        };
        let next_evidence = local_checkpoint::capture(&next_url, &next_page, None);
        store
            .checkpoint_local(&id, &next_page, &next_evidence)
            .await?;
        let counter: i64 =
            sqlx::query_scalar("SELECT evidence_bytes FROM local_evidence_usage WHERE job_id=?")
                .bind(&id)
                .fetch_one(&store.0)
                .await?;
        let actual: i64 = sqlx::query_scalar(
            "SELECT sum(length(CAST(evidence AS BLOB))) FROM local_page_evidence WHERE job_id=?",
        )
        .bind(&id)
        .fetch_one(&store.0)
        .await?;
        assert!(counter > after);
        assert_eq!(counter, actual);
        let mut changed = evidence.clone();
        changed["version"] = 2.into();
        assert!(store.checkpoint_local(&id, &page, &changed).await.is_err());
        Ok(())
    }

    #[tokio::test]
    async fn transaction_replay_conflict_rollback_and_cancel() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let store = Store::open(dir.path().join("test.sqlite").to_str().unwrap()).await?;
        let report: Report =
            serde_json::from_str(include_str!("../fixtures/contracts/legacy.json"))?;
        let mut request = report.request;
        request.request_id = uuid::Uuid::new_v4();
        let id = request.request_id.to_string();
        store.submit_local(&request).await?;
        store.claim_local(&id).await?.unwrap();
        let page = crate::model::Page {
            url: request.url.to_string(),
            ..Default::default()
        };
        let evidence = local_checkpoint::capture(&request.url, &page, None);
        sqlx::query("CREATE TRIGGER reject_evidence BEFORE INSERT ON local_page_evidence BEGIN SELECT RAISE(ABORT, 'test'); END").execute(&store.0).await?;
        assert!(store.checkpoint_local(&id, &page, &evidence).await.is_err());
        assert!(store.pages(&id).await?.is_empty());
        let usage: i64 =
            sqlx::query_scalar("SELECT count(*) FROM local_evidence_usage WHERE job_id=?")
                .bind(&id)
                .fetch_one(&store.0)
                .await?;
        assert_eq!(usage, 0);
        sqlx::query("DROP TRIGGER reject_evidence")
            .execute(&store.0)
            .await?;
        for mismatch in [
            crate::model::Page {
                depth: 1,
                ..page.clone()
            },
            crate::model::Page {
                in_sitemap: true,
                ..page.clone()
            },
            crate::model::Page {
                is_resource: true,
                ..page.clone()
            },
        ] {
            assert!(
                store
                    .checkpoint_local(&id, &mismatch, &evidence)
                    .await
                    .is_err()
            );
        }
        assert!(store.pages(&id).await?.is_empty());
        store.checkpoint_local(&id, &page, &evidence).await?;
        store.checkpoint_local(&id, &page, &evidence).await?;
        let mut changed = evidence.clone();
        changed["url"] = "https://other.example/".into();
        assert!(store.checkpoint_local(&id, &page, &changed).await.is_err());
        let mut changed = evidence.clone();
        changed["version"] = 2.into();
        assert!(store.checkpoint_local(&id, &page, &changed).await.is_err());
        assert!(store.cancel(&id).await?);
        assert!(store.checkpoint_local(&id, &page, &evidence).await.is_err());
        assert!(store.pending().await?.is_none());
        Ok(())
    }
}
