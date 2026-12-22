//! HTP scans: working time and starts are counted per job.
use anyhow::Result;
use axum::{Json, Router, http::StatusCode, routing::post};
use seosmith::{
    crawler,
    delivery::Delivery,
    families::types::CaptureMode,
    fetch::{Response, Transport},
    generation_error::JobErrorCode,
    model::{CrawlRequest, DeliveryEnvelope, DeliveryReceipt, Page, Report},
    store::{JobView, MAX_SCAN_DELIVERY_ATTEMPTS, ScanProgress, Store},
};
use sqlx::Row;
use std::time::Duration;
use url::Url;

#[path = "support/site.rs"]
mod site;
use site::{Site, request, unpaced};

async fn store() -> Result<(tempfile::TempDir, Store)> {
    let dir = tempfile::tempdir()?;
    let store = Store::open(dir.path().join("s.sqlite").to_str().unwrap()).await?;
    Ok((dir, store))
}

fn small_site() -> Site {
    Site::default()
        .robots("User-agent: *\nAllow: /\n")
        .html(
            "https://site.invalid/",
            "<html><head><title>Home</title></head><body><h1>Home</h1><a href='/a'>a</a><a href='/b'>b</a></body></html>",
        )
        .html("https://site.invalid/a", "<html><head><title>A</title></head><body><h1>A</h1></body></html>")
        .html("https://site.invalid/b", "<html><head><title>B</title></head><body><h1>B</h1></body></html>")
}

async fn mark_scan(store: &Store, id: &str, scan: &str) -> Result<()> {
    sqlx::query("UPDATE jobs SET scan=? WHERE id=?")
        .bind(scan)
        .bind(id)
        .execute(&store.0)
        .await?;
    Ok(())
}

async fn starts(store: &Store, id: &str) -> Result<i64> {
    Ok(sqlx::query_scalar("SELECT starts FROM jobs WHERE id=?")
        .bind(id)
        .fetch_one(&store.0)
        .await?)
}

#[tokio::test]
async fn opening_an_old_database_adds_the_columns_once() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("old.sqlite");
    let options = sqlx::sqlite::SqliteConnectOptions::new()
        .filename(&path)
        .create_if_missing(true);
    let pool = sqlx::sqlite::SqlitePoolOptions::new()
        .max_connections(1)
        .connect_with(options)
        .await?;
    sqlx::raw_sql("CREATE TABLE jobs (id TEXT PRIMARY KEY, request TEXT NOT NULL, state TEXT NOT NULL DEFAULT 'queued', started_at TEXT, report TEXT, report_hash TEXT, error TEXT, delivery_state TEXT NOT NULL DEFAULT 'pending', attempts INTEGER NOT NULL DEFAULT 0, next_attempt INTEGER NOT NULL DEFAULT 0, discovery_truncated INTEGER NOT NULL DEFAULT 0, created INTEGER NOT NULL DEFAULT (unixepoch())); INSERT INTO jobs(id,request,report) VALUES('old','{}','kept');")
        .execute(&pool)
        .await?;
    pool.close().await;
    let path = path.to_str().unwrap();
    Store::open(path).await?.0.close().await;
    let store = Store::open(path).await?;
    let row = sqlx::query("SELECT report,active_seconds,starts,scan FROM jobs WHERE id='old'")
        .fetch_one(&store.0)
        .await?;
    assert_eq!(row.get::<String, _>("report"), "kept");
    assert_eq!(row.get::<i64, _>("active_seconds"), 0);
    assert_eq!(row.get::<i64, _>("starts"), 0);
    assert_eq!(row.get::<Option<String>, _>("scan"), None);
    Ok(())
}

#[tokio::test]
async fn ten_hours_offline_do_not_use_the_scan_time() -> Result<()> {
    let (_d, store) = store().await?;
    let r = request(5, 0);
    let id = r.request_id.to_string();
    store.submit(&r).await?;
    store.claim().await?.unwrap();
    let first = (chrono::Utc::now() - chrono::Duration::hours(10)).to_rfc3339();
    sqlx::query("UPDATE jobs SET started_at=? WHERE id=?")
        .bind(&first)
        .bind(&id)
        .execute(&store.0)
        .await?;
    let report = crawler::crawl_with(&store, &unpaced(&r), &small_site()).await?;
    assert_eq!(report.stop_reason, "frontier_exhausted");
    assert_eq!(report.pages.len(), 3);
    assert_eq!(report.started_at, first);
    Ok(())
}

#[tokio::test]
async fn used_active_seconds_stop_the_crawl() -> Result<()> {
    let (_d, store) = store().await?;
    let r = request(5, 0);
    let id = r.request_id.to_string();
    store.submit(&r).await?;
    store.claim().await?.unwrap();
    store
        .set_active_seconds(&id, r.max_duration_seconds)
        .await?;
    let report = crawler::crawl_with(&store, &unpaced(&r), &small_site()).await?;
    assert_eq!(report.stop_reason, "time_limit");
    assert!(report.pages.is_empty());
    Ok(())
}

/// Page `/` and `/a` take 600 ms; `/b` never answers.
struct SlowThenHung(Site);
impl Transport for SlowThenHung {
    async fn get(&self, url: &Url) -> Result<Response> {
        match url.path() {
            "/b" => std::future::pending().await,
            "/" | "/a" => tokio::time::sleep(Duration::from_millis(600)).await,
            _ => {}
        }
        self.0.get(url).await
    }
}

#[tokio::test]
async fn active_seconds_are_saved_with_each_page() -> Result<()> {
    let (_d, store) = store().await?;
    let r = request(5, 0);
    let id = r.request_id.to_string();
    store.submit(&r).await?;
    store.claim().await?.unwrap();
    store.set_active_seconds(&id, 30).await?;
    let fetch = SlowThenHung(small_site());
    let job = unpaced(&r);
    // The crawl never finishes, so only the per-page saves can have written.
    assert!(
        tokio::time::timeout(
            Duration::from_secs(3),
            crawler::crawl_with(&store, &job, &fetch)
        )
        .await
        .is_err()
    );
    assert_eq!(store.pages(&id).await?.len(), 2);
    // 30 s from earlier runs plus at least 1.2 s of this one.
    let saved = store.active_seconds(&id).await?;
    assert!((31..=33).contains(&saved), "saved {saved}");
    Ok(())
}

#[tokio::test]
async fn fifth_start_of_an_open_scan_fails_it() -> Result<()> {
    let (_d, store) = store().await?;
    let r = request(5, 0);
    let id = r.request_id.to_string();
    store.submit(&r).await?;
    mark_scan(&store, &id, "open").await?;
    for _ in 0..4 {
        assert!(store.claim().await?.is_some());
        store.recover().await?;
    }
    assert!(store.claim().await?.is_none());
    let view = store.view(&id).await?.unwrap();
    assert_eq!(view.state, "failed");
    assert_eq!(view.error.as_deref(), Some("too_many_attempts"));
    Ok(())
}

#[tokio::test]
async fn a_failed_scan_does_not_block_the_next_job() -> Result<()> {
    let (_d, store) = store().await?;
    let stuck = request(5, 0);
    let next = request(5, 0);
    store.submit(&stuck).await?;
    mark_scan(&store, &stuck.request_id.to_string(), "open").await?;
    sqlx::query("UPDATE jobs SET starts=4,created=created-100")
        .execute(&store.0)
        .await?;
    store.submit(&next).await?;
    assert_eq!(store.claim().await?.unwrap().request_id, next.request_id);
    Ok(())
}

#[tokio::test]
async fn a_clean_stop_is_not_counted() -> Result<()> {
    let (_d, store) = store().await?;
    let r = request(5, 0);
    let id = r.request_id.to_string();
    store.submit(&r).await?;
    mark_scan(&store, &id, "open").await?;
    for _ in 0..10 {
        assert!(store.claim().await?.is_some());
        store.release(&id).await?;
    }
    assert_eq!(starts(&store, &id).await?, 0);
    assert!(store.claim().await?.is_some());
    // A cancelled job stays cancelled.
    store.cancel(&id).await?;
    store.release(&id).await?;
    assert_eq!(store.view(&id).await?.unwrap().state, "cancelled");
    Ok(())
}

#[tokio::test]
async fn jobs_not_from_htp_have_no_start_limit() -> Result<()> {
    let (_d, store) = store().await?;
    let r = request(5, 0);
    store.submit(&r).await?;
    for _ in 0..10 {
        assert!(store.claim().await?.is_some());
        store.recover().await?;
    }
    assert!(store.claim().await?.is_some());
    Ok(())
}

#[tokio::test]
async fn a_released_job_keeps_its_capture_mode_and_saved_pages() -> Result<()> {
    let (_d, store) = store().await?;
    let r = request(5, 0);
    let id = r.request_id.to_string();
    store.submit(&r).await?;
    store.claim_with(CaptureMode::Wire2).await?.unwrap();
    let page = Page {
        url: r.url.to_string(),
        ..Page::default()
    };
    store.save_page(&id, &page).await?;
    store.release(&id).await?;
    store.claim_with(CaptureMode::None).await?.unwrap();
    assert_eq!(store.capture_mode(&id).await?, CaptureMode::Wire2);
    let pages = store.pages(&id).await?;
    assert_eq!(pages.len(), 1);
    assert_eq!(pages[0].url, page.url);
    Ok(())
}

/// A claimed job's finished report, saved and not yet sent.
async fn save_report(store: &Store, r: &CrawlRequest, outcome: &str) -> Result<()> {
    let mut report: Report =
        serde_json::from_str(include_str!("../fixtures/contracts/legacy.json"))?;
    report.request = r.clone();
    report.outcome = outcome.into();
    assert_eq!(store.claim().await?.unwrap().request_id, r.request_id);
    store.finish(&report).await
}

/// A scan from HTP with a saved, unsent report.
async fn saved_scan(store: &Store) -> Result<(CrawlRequest, String)> {
    let r = request(5, 0);
    store.submit_scan(&r).await?;
    save_report(store, &r, "completed").await?;
    let id = r.request_id.to_string();
    Ok((r, id))
}

async fn progress(store: &Store) -> Result<ScanProgress> {
    Ok(store.open_scan().await?.expect("an open scan").1)
}

async fn view(store: &Store, id: &str) -> Result<JobView> {
    Ok(store.view(id).await?.unwrap())
}

fn failed(code: &str) -> ScanProgress {
    ScanProgress::Failed(code.into())
}

/// Stand-in HTP: answers every delivery with `status`, after stopping the scan
/// when `stop` is set, as a stop that arrives while a send is in flight.
async fn htp(status: StatusCode, stop: Option<(Store, String)>) -> Result<Delivery> {
    let app = Router::new().route(
        "/policy-audits",
        post(move |Json(body): Json<DeliveryEnvelope>| async move {
            if let Some((store, id)) = stop {
                store.stop_scan(&id).await.unwrap();
            }
            (
                status,
                Json(DeliveryReceipt {
                    delivery_id: body.delivery_id,
                    sha256: body.sha256,
                    accepted: true,
                }),
            )
        }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let url = format!("http://{}/policy-audits", listener.local_addr()?);
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    Delivery::new(url.parse()?, "t".repeat(32))
}

async fn fail_one_send(store: &Store, id: &str, attempts: i64) -> Result<JobView> {
    sqlx::query("UPDATE jobs SET attempts=?,next_attempt=0 WHERE id=?")
        .bind(attempts)
        .bind(id)
        .execute(&store.0)
        .await?;
    let delivery = htp(StatusCode::SERVICE_UNAVAILABLE, None).await?;
    assert!(delivery.tick(store).await?);
    view(store, id).await
}

#[tokio::test]
async fn progress_follows_the_job() -> Result<()> {
    let (_d, store) = store().await?;
    let r = request(5, 0);
    let id = r.request_id.to_string();
    assert_eq!(store.open_scan().await?, None);
    store.submit_scan(&r).await?;
    assert_eq!(
        store.open_scan().await?,
        Some((r.request_id, ScanProgress::Working))
    );
    store.claim().await?.unwrap();
    assert_eq!(progress(&store).await?, ScanProgress::Working);
    store.release(&id).await?;
    save_report(&store, &r, "completed").await?;
    assert_eq!(progress(&store).await?, ScanProgress::Working);
    let (_, _, sha, _) = store.pending().await?.unwrap();
    store.delivered(&id, &sha).await?;
    assert_eq!(progress(&store).await?, ScanProgress::Delivered);
    store.close_scan(&id).await?;
    assert_eq!(store.open_scan().await?, None);

    let (_, rejected) = saved_scan(&store).await?;
    let (_, _, sha, _) = store.pending().await?.unwrap();
    store
        .delivery_rejected(&rejected, &sha, "htp_semantic_mismatch")
        .await?;
    assert_eq!(progress(&store).await?, failed("htp_semantic_mismatch"));
    store.close_scan(&rejected).await?;

    let r = request(5, 0);
    let id = r.request_id.to_string();
    store.submit_scan(&r).await?;
    store.cancel(&id).await?;
    assert_eq!(progress(&store).await?, failed("stopped_by_operator"));
    store.close_scan(&id).await?;

    let r = request(5, 0);
    let id = r.request_id.to_string();
    store.submit_scan(&r).await?;
    store.claim().await?.unwrap();
    store.fail_with(&id, JobErrorCode::StoreError).await?;
    assert_eq!(progress(&store).await?, failed("store_error"));
    sqlx::query("UPDATE jobs SET error=NULL WHERE id=?")
        .bind(&id)
        .execute(&store.0)
        .await?;
    assert_eq!(progress(&store).await?, failed("crawl_internal_error"));
    Ok(())
}

#[tokio::test]
async fn closing_a_job_not_from_htp_does_not_make_it_a_scan() -> Result<()> {
    let (_d, store) = store().await?;
    let r = request(5, 0);
    let id = r.request_id.to_string();
    store.submit(&r).await?;
    store.close_scan(&id).await?;
    store.stop_scan(&id).await?;
    assert_eq!(view(&store, &id).await?.state, "queued");
    assert!(store.claim().await?.is_some());
    Ok(())
}

#[tokio::test]
async fn a_failed_outcome_with_a_report_is_working_until_sent() -> Result<()> {
    let (_d, store) = store().await?;
    let r = request(5, 0);
    let id = r.request_id.to_string();
    store.submit_scan(&r).await?;
    save_report(&store, &r, "failed").await?;
    assert_eq!(view(&store, &id).await?.state, "failed");
    assert_eq!(progress(&store).await?, ScanProgress::Working);
    assert!(htp(StatusCode::OK, None).await?.tick(&store).await?);
    assert_eq!(progress(&store).await?, ScanProgress::Delivered);
    Ok(())
}

#[tokio::test]
async fn stop_cancels_a_crawl_and_withholds_a_saved_report() -> Result<()> {
    let (_d, store) = store().await?;
    for claimed in [false, true] {
        let r = request(5, 0);
        let id = r.request_id.to_string();
        store.submit_scan(&r).await?;
        if claimed {
            store.claim().await?.unwrap();
        }
        store.stop_scan(&id).await?;
        assert_eq!(view(&store, &id).await?.state, "cancelled");
        assert_eq!(store.open_scan().await?, None);
        assert!(store.claim().await?.is_none());
    }

    let (_, id) = saved_scan(&store).await?;
    let (_, _, sha, _) = store.pending().await?.unwrap();
    store.stop_scan(&id).await?;
    assert!(store.pending().await?.is_none());
    assert_eq!(store.open_scan().await?, None);
    let stopped = view(&store, &id).await?;
    assert_eq!(stopped.state, "completed");
    assert_eq!(stopped.delivery_state, "rejected");
    assert_eq!(stopped.error.as_deref(), Some("stopped_by_operator"));
    assert!(store.idle().await?);
    // A receipt for a send made before the stop.
    store.delivered(&id, &sha).await?;
    assert_eq!(store.open_scan().await?, None);
    assert!(store.pending().await?.is_none());
    Ok(())
}

#[tokio::test]
async fn a_stop_during_a_send_is_final() -> Result<()> {
    for status in [
        StatusCode::OK,
        StatusCode::SERVICE_UNAVAILABLE,
        StatusCode::UNPROCESSABLE_ENTITY,
        StatusCode::CONFLICT,
        StatusCode::PAYLOAD_TOO_LARGE,
    ] {
        let (_d, store) = store().await?;
        let (_, id) = saved_scan(&store).await?;
        let delivery = htp(status, Some((store.clone(), id.clone()))).await?;
        assert!(delivery.tick(&store).await?, "{status}");
        assert_eq!(store.open_scan().await?, None, "{status}");
        assert!(store.pending().await?.is_none(), "{status}");
        let job = view(&store, &id).await?;
        if status == StatusCode::OK {
            assert_eq!(job.delivery_state, "delivered");
        } else {
            assert_eq!(job.delivery_state, "rejected", "{status}");
            assert_eq!(
                job.error.as_deref(),
                Some("stopped_by_operator"),
                "{status}"
            );
        }
    }
    Ok(())
}

#[tokio::test]
async fn a_cancelled_scan_report_is_never_pending() -> Result<()> {
    for change in [
        "UPDATE jobs SET state='cancelled'",
        "UPDATE jobs SET scan='closed'",
    ] {
        let (_d, store) = store().await?;
        saved_scan(&store).await?;
        sqlx::query(change).execute(&store.0).await?;
        assert!(store.pending().await?.is_none(), "{change}");
    }
    Ok(())
}

#[tokio::test]
async fn the_same_scan_again_keeps_its_result() -> Result<()> {
    let (_d, store) = store().await?;
    let r = request(5, 0);
    let id = r.request_id.to_string();
    store.submit_scan(&r).await?;
    store.claim().await?.unwrap();
    store.fail_with(&id, JobErrorCode::StoreError).await?;
    store.close_scan(&id).await?;
    store.submit_scan(&r).await?;
    assert_eq!(progress(&store).await?, failed("store_error"));
    assert!(store.claim().await?.is_none());
    store.close_scan(&id).await?;

    let (r, id) = saved_scan(&store).await?;
    sqlx::query("UPDATE jobs SET attempts=3,next_attempt=unixepoch()+3600 WHERE id=?")
        .bind(&id)
        .execute(&store.0)
        .await?;
    let sha: String = sqlx::query_scalar("SELECT report_hash FROM jobs WHERE id=?")
        .bind(&id)
        .fetch_one(&store.0)
        .await?;
    store.delivered(&id, &sha).await?;
    store.close_scan(&id).await?;
    store.submit_scan(&r).await?;
    assert_eq!(progress(&store).await?, ScanProgress::Working);
    let (again, _, again_sha, attempts) = store.pending().await?.expect("due now");
    assert_eq!((again, again_sha, attempts), (id.clone(), sha, 0));
    assert!(store.claim().await?.is_none());

    store.stop_scan(&id).await?;
    store.submit_scan(&r).await?;
    assert_eq!(progress(&store).await?, failed("stopped_by_operator"));
    assert!(store.pending().await?.is_none());
    Ok(())
}

#[tokio::test]
async fn a_job_not_from_htp_with_the_same_id_becomes_a_scan() -> Result<()> {
    let (_d, store) = store().await?;
    let r = request(5, 0);
    store.submit(&r).await?;
    store.submit_scan(&r).await?;
    assert_eq!(
        store.open_scan().await?,
        Some((r.request_id, ScanProgress::Working))
    );
    assert!(store.claim().await?.is_some());
    assert!(store.claim().await?.is_none());
    Ok(())
}

#[tokio::test]
async fn a_delivered_scan_whose_report_was_pruned_fails_with_report_unavailable() -> Result<()> {
    let (_d, store) = store().await?;
    let (r, id) = saved_scan(&store).await?;
    assert!(htp(StatusCode::OK, None).await?.tick(&store).await?);
    store.close_scan(&id).await?;
    sqlx::query("UPDATE jobs SET created=unixepoch()-2592001")
        .execute(&store.0)
        .await?;
    store.prune().await?;
    assert!(store.report(&id).await?.is_none());
    store.submit_scan(&r).await?;
    assert_eq!(progress(&store).await?, failed("report_unavailable"));
    assert!(store.claim().await?.is_none());
    assert!(store.pending().await?.is_none());
    Ok(())
}

#[tokio::test]
async fn pruning_leaves_an_open_scan_alone() -> Result<()> {
    let (_d, store) = store().await?;
    let (_, id) = saved_scan(&store).await?;
    assert!(htp(StatusCode::OK, None).await?.tick(&store).await?);
    sqlx::query("UPDATE jobs SET created=unixepoch()-2592001")
        .execute(&store.0)
        .await?;
    store.prune().await?;
    assert!(store.report(&id).await?.is_some());
    assert!(store.next(&id).await?.is_some());
    store.close_scan(&id).await?;
    store.prune().await?;
    assert!(store.report(&id).await?.is_none());
    assert!(store.next(&id).await?.is_none());
    Ok(())
}

#[tokio::test]
async fn the_same_id_with_other_limits_is_an_error() -> Result<()> {
    let (_d, store) = store().await?;
    let r = request(5, 0);
    store.submit_scan(&r).await?;
    let mut other = r.clone();
    other.max_pages = 6;
    assert!(store.submit_scan(&other).await.is_err());
    let local = request(5, 0);
    store.submit_local(&local).await?;
    assert!(store.submit_scan(&local).await.is_err());
    assert_eq!(store.open_scan().await?.unwrap().0, r.request_id);
    Ok(())
}

#[tokio::test]
async fn idle_is_false_with_any_queued_running_or_unsent_job() -> Result<()> {
    let (_d, store) = store().await?;
    assert!(store.idle().await?);
    let r = request(5, 0);
    let id = r.request_id.to_string();
    store.submit(&r).await?;
    assert!(!store.idle().await?, "queued");
    store.claim().await?.unwrap();
    assert!(!store.idle().await?, "running");
    store.release(&id).await?;
    save_report(&store, &r, "completed").await?;
    assert!(!store.idle().await?, "unsent");
    assert!(htp(StatusCode::OK, None).await?.tick(&store).await?);
    assert!(store.idle().await?, "delivered");

    let (_, id) = saved_scan(&store).await?;
    assert!(htp(StatusCode::OK, None).await?.tick(&store).await?);
    assert!(!store.idle().await?, "open scan");
    store.close_scan(&id).await?;
    assert!(store.idle().await?, "closed scan");

    // Local jobs count as the queue limit counts them: only until they end.
    let local = request(5, 0);
    let id = local.request_id.to_string();
    store.submit_local(&local).await?;
    assert!(!store.idle().await?, "local queued");
    store.claim_local(&id).await?.unwrap();
    assert!(!store.idle().await?, "local running");
    store.finish_local_only(&id).await?;
    assert!(store.idle().await?, "local only");
    Ok(())
}

#[tokio::test]
async fn thirtieth_failed_delivery_gives_up_with_htp_delivery_expired() -> Result<()> {
    let (_d, store) = store().await?;
    let (_, id) = saved_scan(&store).await?;
    assert_eq!(MAX_SCAN_DELIVERY_ATTEMPTS, 30);
    let job = fail_one_send(&store, &id, 28).await?;
    assert_eq!((job.delivery_state.as_str(), job.attempts), ("pending", 29));
    assert_eq!(progress(&store).await?, ScanProgress::Working);
    let job = fail_one_send(&store, &id, 29).await?;
    assert_eq!(
        (job.delivery_state.as_str(), job.attempts),
        ("rejected", 30)
    );
    assert_eq!(progress(&store).await?, failed("htp_delivery_expired"));
    assert!(store.pending().await?.is_none());

    // `retry` itself says which failure gave the report up.
    let (_, id) = saved_scan(&store).await?;
    sqlx::query("UPDATE jobs SET attempts=28 WHERE id=?")
        .bind(&id)
        .execute(&store.0)
        .await?;
    assert!(!store.retry(&id, 28).await?);
    assert!(store.retry(&id, 29).await?);
    Ok(())
}

#[tokio::test]
async fn a_two_day_old_unsent_report_is_retried_not_dropped() -> Result<()> {
    let (_d, store) = store().await?;
    let (_, id) = saved_scan(&store).await?;
    sqlx::query("UPDATE jobs SET created=unixepoch()-172800")
        .execute(&store.0)
        .await?;
    let job = fail_one_send(&store, &id, 3).await?;
    assert_eq!((job.delivery_state.as_str(), job.attempts), ("pending", 4));
    assert_eq!(progress(&store).await?, ScanProgress::Working);
    Ok(())
}

#[tokio::test]
async fn other_jobs_keep_retrying_after_thirty_attempts() -> Result<()> {
    let (_d, store) = store().await?;
    let r = request(5, 0);
    let id = r.request_id.to_string();
    store.submit(&r).await?;
    save_report(&store, &r, "completed").await?;
    let job = fail_one_send(&store, &id, 40).await?;
    assert_eq!((job.delivery_state.as_str(), job.attempts), ("pending", 41));
    assert_eq!(job.error.as_deref(), Some("htp_delivery_failed"));
    Ok(())
}
