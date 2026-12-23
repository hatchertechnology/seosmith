//! HTP scans: working time and starts are counted per job, and the task that
//! takes scans from HTP, against a stand-in HTP.
use anyhow::Result;
use axum::{
    Json, Router,
    extract::{Request, State},
    http::{StatusCode, header},
    routing::post,
};
use seosmith::{
    crawler,
    delivery::Delivery,
    families::types::CaptureMode,
    fetch::{Response, Transport},
    generation_error::JobErrorCode,
    model::{CrawlRequest, DeliveryEnvelope, DeliveryReceipt, Page, Report},
    scans::{ScanClient, ScanTiming, run_scans},
    store::{JobView, MAX_SCAN_DELIVERY_ATTEMPTS, ScanProgress, Store},
};
use serde_json::json;
use sqlx::Row;
use std::{
    collections::VecDeque,
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};
use tokio::{sync::watch, task::JoinHandle};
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
    let row = sqlx::query(
        "SELECT report,active_seconds,starts,scan,slow_answers,closed_at FROM jobs WHERE id='old'",
    )
    .fetch_one(&store.0)
    .await?;
    assert_eq!(row.get::<String, _>("report"), "kept");
    assert_eq!(row.get::<i64, _>("active_seconds"), 0);
    assert_eq!(row.get::<i64, _>("starts"), 0);
    assert_eq!(row.get::<Option<String>, _>("scan"), None);
    assert_eq!(row.get::<i64, _>("slow_answers"), 0);
    assert_eq!(row.get::<Option<i64>, _>("closed_at"), None);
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

/// Remembers which pages were asked for.
struct Recorded(Site, Mutex<Vec<String>>);
impl Transport for Recorded {
    async fn get(&self, url: &Url) -> Result<Response> {
        self.1.lock().unwrap().push(url.path().to_owned());
        self.0.get(url).await
    }
}

#[tokio::test]
async fn a_job_stopped_during_the_delay_fetches_no_other_page() -> Result<()> {
    for scan in [true, false] {
        let (_d, store) = store().await?;
        let r = CrawlRequest {
            delay_ms: 2000,
            ..request(5, 0)
        };
        let id = r.request_id.to_string();
        if scan {
            store.submit_scan(&r).await?;
        } else {
            store.submit(&r).await?;
        }
        store.claim().await?.unwrap();
        let site = Recorded(small_site(), Mutex::default());
        // The next delay begins as soon as the first page is saved.
        let stop = async {
            while store.pages(&id).await?.is_empty() {
                tokio::time::sleep(ms(5)).await;
            }
            tokio::time::sleep(ms(50)).await;
            if scan {
                store.stop_scan(&id).await
            } else {
                store.cancel(&id).await.map(drop)
            }
        };
        let (report, stopped) = tokio::join!(crawler::crawl_with(&store, &r, &site), stop);
        stopped?;
        let report = report?;
        assert_eq!(
            (report.outcome.as_str(), report.stop_reason.as_str()),
            ("cancelled", "cancelled")
        );
        assert_eq!(report.pages.len(), 1);
        let asked = site.1.lock().unwrap().clone();
        assert!(!asked.iter().any(|p| p == "/a" || p == "/b"), "{asked:?}");
    }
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
    sqlx::query("UPDATE jobs SET closed_at=unixepoch()-2592001")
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
    Ok(())
}

/// The rows a job has besides its own: pages and the four kinds of evidence.
async fn detail_rows(store: &Store, id: &str) -> Result<i64> {
    Ok(sqlx::query_scalar(
        "SELECT (SELECT count(*) FROM frontier WHERE job_id=?1)
            +(SELECT count(*) FROM local_page_evidence WHERE job_id=?1)
            +(SELECT count(*) FROM local_sitemap_run WHERE job_id=?1)
            +(SELECT count(*) FROM local_robots_run WHERE job_id=?1)
            +(SELECT count(*) FROM local_evidence_usage WHERE job_id=?1)",
    )
    .bind(id)
    .fetch_one(&store.0)
    .await?)
}

#[tokio::test]
async fn closed_scans_are_pruned_thirty_days_after_they_finished() -> Result<()> {
    let (_d, store) = store().await?;
    // Each way a scan ends, and an operator's own rejected job.
    let (_, delivered) = saved_scan(&store).await?;
    assert!(htp(StatusCode::OK, None).await?.tick(&store).await?);
    store.close_scan(&delivered).await?;
    let (rejected, rejected_id) = saved_scan(&store).await?;
    assert!(htp(StatusCode::CONFLICT, None).await?.tick(&store).await?);
    store.close_scan(&rejected_id).await?;
    let (_, unsent) = saved_scan(&store).await?;
    store.stop_scan(&unsent).await?;
    let stopped = request(5, 0);
    store.submit_scan(&stopped).await?;
    store.stop_scan(&stopped.request_id.to_string()).await?;
    let failed_scan = request(5, 0);
    let failed_id = failed_scan.request_id.to_string();
    store.submit_scan(&failed_scan).await?;
    store.claim().await?.unwrap();
    store
        .fail_with(&failed_id, JobErrorCode::StoreError)
        .await?;
    store.close_scan(&failed_id).await?;
    let own = request(5, 0);
    let own_id = own.request_id.to_string();
    store.submit(&own).await?;
    save_report(&store, &own, "completed").await?;
    assert!(htp(StatusCode::CONFLICT, None).await?.tick(&store).await?);

    let scans = [
        delivered,
        rejected_id.clone(),
        unsent,
        stopped.request_id.to_string(),
        failed_id,
    ];
    for id in scans.iter().chain([&own_id]) {
        for insert in [
            "INSERT INTO local_page_evidence(job_id,url,evidence) VALUES(?,'u','{}')",
            "INSERT INTO local_sitemap_run(job_id,evidence) VALUES(?,'{}')",
            "INSERT INTO local_robots_run(job_id,evidence) VALUES(?,'{}')",
            "INSERT INTO local_evidence_usage(job_id,evidence_bytes) VALUES(?,2)",
        ] {
            sqlx::query(insert).bind(id).execute(&store.0).await?;
        }
        assert_eq!(detail_rows(&store, id).await?, 5);
    }
    // Received long ago, finished 29 days and 23 hours ago.
    sqlx::query("UPDATE jobs SET created=0,closed_at=closed_at-2588400 WHERE scan='closed'")
        .execute(&store.0)
        .await?;
    sqlx::query("UPDATE jobs SET created=0 WHERE scan IS NULL")
        .execute(&store.0)
        .await?;
    store.prune().await?;
    for id in &scans {
        assert_eq!(detail_rows(&store, id).await?, 5);
    }
    sqlx::query("UPDATE jobs SET closed_at=closed_at-7200 WHERE scan='closed'")
        .execute(&store.0)
        .await?;
    store.prune().await?;
    for id in &scans {
        assert_eq!(detail_rows(&store, id).await?, 0);
        assert!(store.report(id).await?.is_none());
    }
    assert_eq!(detail_rows(&store, &own_id).await?, 5);
    assert!(store.report(&own_id).await?.is_some());
    // The outcome stays, for a scan that HTP hands out again.
    store.submit_scan(&rejected).await?;
    assert_eq!(progress(&store).await?, failed("htp_delivery_conflict"));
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
    assert_eq!(store.retry(&id, 28).await?, None);
    assert_eq!(
        store.retry(&id, 29).await?.as_deref(),
        Some("htp_delivery_expired")
    );
    Ok(())
}

/// Stand-in HTP that gives these answers in turn, the last one for ever.
async fn answering(answers: &[(u16, &str)]) -> Result<Delivery> {
    let mut left: VecDeque<(u16, String)> =
        answers.iter().map(|(s, b)| (*s, (*b).into())).collect();
    let last = left.back().cloned().unwrap();
    let script = Arc::new(Mutex::new(move || {
        left.pop_front().unwrap_or_else(|| last.clone())
    }));
    let app = Router::new().route(
        "/policy-audits",
        post(move |Json(body): Json<DeliveryEnvelope>| async move {
            let (status, text) = (script.lock().unwrap())();
            let receipt =
                json!({"delivery_id": body.delivery_id, "sha256": body.sha256, "accepted": true});
            let text = if status == 200 {
                receipt.to_string()
            } else {
                text
            };
            (StatusCode::from_u16(status).unwrap(), text)
        }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let url = format!("http://{}/policy-audits", listener.local_addr()?);
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    Delivery::new(url.parse()?, "t".repeat(32))
}

const TOO_SLOW: [(u16, &str); 3] = [
    (503, r#"{"error":"body_timeout"}"#),
    (503, r#"{"error":"validation_timeout"}"#),
    (503, r#"{"error":"commit_timeout"}"#),
];

/// Sends the due report `n` times, without the back-off.
async fn send(delivery: &Delivery, store: &Store, n: usize) -> Result<()> {
    for _ in 0..n {
        sqlx::query("UPDATE jobs SET next_attempt=0")
            .execute(&store.0)
            .await?;
        assert!(delivery.tick(store).await?);
    }
    Ok(())
}

#[tokio::test]
async fn four_too_slow_answers_then_success_delivers() -> Result<()> {
    for slow in TOO_SLOW {
        let (_d, store) = store().await?;
        let (r, id) = saved_scan(&store).await?;
        let delivery = answering(&[slow, slow, slow, slow, (200, "")]).await?;
        send(&delivery, &store, 4).await?;
        assert_eq!(progress(&store).await?, ScanProgress::Working);
        send(&delivery, &store, 1).await?;
        assert_eq!(progress(&store).await?, ScanProgress::Delivered);
        // Handed out again, the same report starts with a clean count.
        store.close_scan(&id).await?;
        store.submit_scan(&r).await?;
        send(&answering(&[slow]).await?, &store, 4).await?;
        assert_eq!(progress(&store).await?, ScanProgress::Working);
    }
    Ok(())
}

#[tokio::test]
async fn the_fifth_too_slow_answer_ends_the_scan() -> Result<()> {
    let [body, validation, commit] = TOO_SLOW;
    let down = (503, r#"{"error":"unavailable"}"#);
    for answers in [
        vec![body; 5],
        vec![validation; 5],
        vec![commit; 5],
        // The count is of all such answers, whatever came between them.
        vec![body, down, validation, commit, down, body, validation],
    ] {
        let (_d, store) = store().await?;
        let (_, id) = saved_scan(&store).await?;
        let delivery = answering(&answers).await?;
        send(&delivery, &store, answers.len() - 1).await?;
        assert_eq!(progress(&store).await?, ScanProgress::Working);
        send(&delivery, &store, 1).await?;
        assert_eq!(progress(&store).await?, failed("report_upload_timeout"));
        assert_eq!(view(&store, &id).await?.delivery_state, "rejected");
        assert!(store.pending().await?.is_none());
    }
    Ok(())
}

#[tokio::test]
async fn an_outage_never_counts_as_too_slow() -> Result<()> {
    for outage in [
        (503, r#"{"error":"unavailable"}"#),
        (503, r#"{"error":"validation_unavailable"}"#),
        (503, r#"{"error":"validator_disabled"}"#),
        (503, r#"{"error":"policy_receiver_unavailable"}"#),
        (503, r#"{"error":"busy"}"#),
        (429, r#"{"error":"busy"}"#),
        // A gateway, whatever its page says.
        (502, r#"{"error":"body_timeout"}"#),
        (504, r#"{"error":"commit_timeout"}"#),
        (408, ""),
        (503, ""),
        (503, "<html>body_timeout</html>"),
        (503, r#""body_timeout""#),
    ] {
        let (_d, store) = store().await?;
        let (_, id) = saved_scan(&store).await?;
        send(&answering(&[outage]).await?, &store, 8).await?;
        assert_eq!(progress(&store).await?, ScanProgress::Working, "{outage:?}");
        assert_eq!(view(&store, &id).await?.attempts, 8);
        send(&answering(&[TOO_SLOW[0]]).await?, &store, 4).await?;
        assert_eq!(progress(&store).await?, ScanProgress::Working, "{outage:?}");
    }
    // Nobody answers at all.
    let (_d, store) = store().await?;
    saved_scan(&store).await?;
    let nobody = Delivery::new("http://127.0.0.1:1/policy-audits".parse()?, "t".repeat(32))?;
    send(&nobody, &store, 8).await?;
    assert_eq!(progress(&store).await?, ScanProgress::Working);
    Ok(())
}

#[tokio::test]
async fn other_jobs_keep_retrying_after_too_slow_answers() -> Result<()> {
    let (_d, store) = store().await?;
    let r = request(5, 0);
    let id = r.request_id.to_string();
    store.submit(&r).await?;
    save_report(&store, &r, "completed").await?;
    send(&answering(&TOO_SLOW).await?, &store, 8).await?;
    let job = view(&store, &id).await?;
    assert_eq!((job.delivery_state.as_str(), job.attempts), ("pending", 8));
    assert_eq!(job.error.as_deref(), Some("htp_delivery_failed"));
    Ok(())
}

/// HTP answers `body_timeout` while the report is still being sent.
#[tokio::test]
async fn an_answer_during_the_upload_is_read() -> Result<()> {
    let (_d, store) = store().await?;
    let (_, id) = saved_scan(&store).await?;
    // More than the socket buffers hold.
    sqlx::query("UPDATE jobs SET report=? WHERE id=?")
        .bind("x".repeat(30 * 1024 * 1024))
        .bind(&id)
        .execute(&store.0)
        .await?;
    let app = Router::new().route(
        "/policy-audits",
        post(|request: Request| async move {
            let _unread = request;
            tokio::time::sleep(ms(200)).await;
            (StatusCode::SERVICE_UNAVAILABLE, TOO_SLOW[0].1)
        }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let url = format!("http://{}/policy-audits", listener.local_addr()?);
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let delivery = Delivery::new(url.parse()?, "t".repeat(32))?;
    send(&delivery, &store, 5).await?;
    assert_eq!(progress(&store).await?, failed("report_upload_timeout"));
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

// Taking scans from HTP.

const TOKEN: &str = "stand-in-worker-token-0123456789abcdef";

/// The answer the stand-in gives: a status and a body.
type Answer = (u16, String);

fn ok(body: &str) -> Answer {
    (200, body.into())
}
fn nothing() -> Answer {
    (204, String::new())
}
fn status(code: u16) -> Answer {
    (code, String::new())
}
fn html() -> Answer {
    ok("<!doctype html><title>Sign in</title>")
}
fn scan(r: &CrawlRequest) -> Answer {
    ok(&serde_json::to_string(r).unwrap())
}

/// Scripted answers for one route: `next` first, then always `then`.
struct Route {
    next: VecDeque<Answer>,
    then: Answer,
}
impl Route {
    fn always(then: Answer) -> Self {
        Self {
            next: VecDeque::new(),
            then,
        }
    }
    fn take(&mut self) -> Answer {
        self.next.pop_front().unwrap_or_else(|| self.then.clone())
    }
}

struct Script {
    claim: Route,
    report: Route,
    fail: Route,
    /// Each request as "claim", "report <id>" or "fail <id> <code>".
    calls: Vec<(Instant, String)>,
    /// When set, the job row is read at each "still working".
    watch: Option<Store>,
    rows: Vec<(String, Option<String>)>,
    /// How long a claim takes to answer.
    claim_delay: Duration,
}

#[derive(Clone)]
struct Htp {
    script: Arc<Mutex<Script>>,
    base: Url,
}
impl Htp {
    async fn start() -> Result<Self> {
        let script = Arc::new(Mutex::new(Script {
            claim: Route::always(nothing()),
            report: Route::always(ok(r#"{"continue":true}"#)),
            fail: Route::always(ok(r#"{"ok":true}"#)),
            calls: Vec::new(),
            watch: None,
            rows: Vec::new(),
            claim_delay: Duration::ZERO,
        }));
        let app = Router::new()
            .route("/scans/{*path}", post(stand_in))
            .with_state(script.clone());
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let base = format!("http://{}/scans", listener.local_addr()?).parse()?;
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        Ok(Self { script, base })
    }
    fn set<T>(&self, change: impl FnOnce(&mut Script) -> T) -> T {
        change(&mut self.script.lock().unwrap())
    }
    fn calls(&self, start: &str) -> Vec<(Instant, String)> {
        self.set(|s| {
            s.calls
                .iter()
                .filter(|(_, call)| call.starts_with(start))
                .cloned()
                .collect()
        })
    }
    fn count(&self, start: &str) -> usize {
        self.calls(start).len()
    }
    /// The failures reported so far, without their times.
    fn fails(&self) -> Vec<String> {
        self.calls("fail").into_iter().map(|c| c.1).collect()
    }
    /// Waits until `n` requests of this kind have arrived.
    async fn wait(&self, start: &str, n: usize) {
        eventually(|| async move { self.count(start) >= n }).await;
    }
    /// Waits for `n` more requests of this kind.
    async fn more(&self, start: &str, n: usize) {
        self.wait(start, self.count(start) + n).await;
    }
    fn client(&self) -> ScanClient {
        ScanClient::new(self.base.clone(), TOKEN.into()).unwrap()
    }
}

async fn stand_in(
    State(script): State<Arc<Mutex<Script>>>,
    request: Request,
) -> (StatusCode, String) {
    assert_eq!(
        request.headers()[header::AUTHORIZATION],
        format!("Bearer {TOKEN}")
    );
    let path = request
        .uri()
        .path()
        .trim_start_matches("/scans/")
        .to_owned();
    let body = axum::body::to_bytes(request.into_body(), 1024)
        .await
        .unwrap();
    let now = Instant::now();
    let (answer, delay, store) = {
        let mut s = script.lock().unwrap();
        let parts: Vec<_> = path.split('/').collect();
        let (call, answer, delay) = match parts[..] {
            ["claim"] => ("claim".into(), s.claim.take(), s.claim_delay),
            [id, "report"] => (format!("report {id}"), s.report.take(), Duration::ZERO),
            [id, "fail"] => {
                let body: serde_json::Value = serde_json::from_slice(&body).unwrap();
                let code = body["code"].as_str().unwrap();
                (format!("fail {id} {code}"), s.fail.take(), Duration::ZERO)
            }
            _ => panic!("unknown route"),
        };
        let store = s.watch.clone().filter(|_| call.starts_with("report"));
        s.calls.push((now, call));
        (answer, delay, store)
    };
    if let Some(store) = store {
        let row = sqlx::query_as("SELECT state,scan FROM jobs")
            .fetch_one(&store.0)
            .await
            .unwrap();
        script.lock().unwrap().rows.push(row);
    }
    tokio::time::sleep(delay).await;
    (StatusCode::from_u16(answer.0).unwrap(), answer.1)
}

async fn eventually<F: Future<Output = bool>>(mut done: impl FnMut() -> F) {
    let deadline = Instant::now() + Duration::from_secs(30);
    while !done().await {
        assert!(Instant::now() < deadline, "did not happen in 30 s");
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
}

fn ms(n: u64) -> Duration {
    Duration::from_millis(n)
}

fn fast() -> ScanTiming {
    ScanTiming {
        poll: ms(10),
        heartbeat: ms(10),
        idle: ms(10),
        max_backoff: ms(80),
    }
}

/// The running task. Dropping it tells the task to stop.
struct Task {
    stop: watch::Sender<bool>,
    task: JoinHandle<()>,
}
impl Task {
    fn start(store: &Store, htp: &Htp, timing: ScanTiming) -> Self {
        let (stop, stopped) = watch::channel(false);
        let task = tokio::spawn(run_scans(store.clone(), htp.client(), timing, stopped));
        Self { stop, task }
    }
    async fn stop(self) -> Result<()> {
        assert!(!self.task.is_finished(), "the task ended by itself");
        self.stop.send(true)?;
        tokio::time::timeout(Duration::from_secs(10), self.task).await??;
        Ok(())
    }
}

async fn scan_column(store: &Store, id: &str) -> String {
    sqlx::query_scalar("SELECT scan FROM jobs WHERE id=?")
        .bind(id)
        .fetch_one(&store.0)
        .await
        .unwrap()
}

async fn closed(store: &Store, id: &str) {
    eventually(|| async { scan_column(store, id).await == "closed" }).await;
}

async fn job_count(store: &Store) -> Result<i64> {
    Ok(sqlx::query_scalar("SELECT count(*) FROM jobs")
        .fetch_one(&store.0)
        .await?)
}

/// An HTP answer to `claim`: one scan, then nothing.
fn hand_out(htp: &Htp) -> (CrawlRequest, String) {
    let r = request(5, 0);
    let id = r.request_id.to_string();
    htp.set(|s| s.claim.next.push_back(scan(&r)));
    (r, id)
}

#[tokio::test]
async fn the_default_timing_is_the_agreed_one() {
    let t = ScanTiming::default();
    let secs = [t.poll, t.heartbeat, t.idle, t.max_backoff].map(|d| d.as_secs());
    assert_eq!(secs, [5, 60, 30, 300]);
}

#[tokio::test]
async fn idle_asks_and_backs_off_on_errors_then_recovers() -> Result<()> {
    let (_d, store) = store().await?;
    let htp = Htp::start().await?;
    htp.set(|s| {
        s.claim.next.extend([
            nothing(),
            status(401),
            status(403),
            status(503),
            html(),
            status(500),
            status(503),
            status(503),
            status(503),
        ]);
    });
    let timing = ScanTiming {
        max_backoff: ms(640),
        ..fast()
    };
    let task = Task::start(&store, &htp, timing);
    htp.wait("claim", 16).await;
    let at: Vec<_> = htp.calls("claim").into_iter().map(|c| c.0).collect();
    let gaps: Vec<_> = at.windows(2).map(|w| w[1] - w[0]).collect();
    assert!(gaps[0] >= ms(10), "idle: {gaps:?}");
    for (gap, least) in gaps[1..9].iter().zip([20, 40, 80, 160, 320, 640, 640, 640]) {
        assert!(*gap >= ms(least), "back-off: {gaps:?}");
    }
    assert!(gaps[8] < ms(1280), "not capped: {gaps:?}");
    // Without the reset these six waits would take 3.8 s.
    assert!(at[15] - at[9] < ms(2000), "not reset: {gaps:?}");
    task.stop().await
}

#[tokio::test]
async fn a_claimed_scan_is_saved_before_anything_else() -> Result<()> {
    let (_d, store) = store().await?;
    let htp = Htp::start().await?;
    let (r, id) = hand_out(&htp);
    htp.set(|s| s.watch = Some(store.clone()));
    // The first "still working" does not wait for a heartbeat to pass.
    let timing = ScanTiming {
        heartbeat: Duration::from_secs(600),
        ..fast()
    };
    let task = Task::start(&store, &htp, timing);
    eventually(|| async { htp.set(|s| !s.rows.is_empty()) }).await;
    assert_eq!(
        htp.set(|s| s.rows[0].clone()),
        ("queued".into(), Some("open".into()))
    );
    assert_eq!(htp.calls("")[1].1, format!("report {id}"));
    assert_eq!(store.claim().await?, Some(r));
    tokio::time::sleep(ms(100)).await;
    assert_eq!(
        htp.count("report"),
        1,
        "the next one waits for the heartbeat"
    );
    task.stop().await
}

#[tokio::test]
async fn no_claim_while_a_scan_or_other_job_is_unfinished() -> Result<()> {
    let (_d, store) = store().await?;
    let other = request(5, 0);
    store.submit(&other).await?;
    let htp = Htp::start().await?;
    let (_, id) = hand_out(&htp);
    let task = Task::start(&store, &htp, fast());
    tokio::time::sleep(ms(150)).await;
    assert_eq!(htp.count(""), 0, "an operator's job is queued");
    assert!(store.cancel(&other.request_id.to_string()).await?);
    htp.wait("report", 5).await;
    assert_eq!(htp.count("claim"), 1);
    assert_eq!(scan_column(&store, &id).await, "open");
    task.stop().await
}

#[tokio::test]
async fn still_working_is_sent_during_a_crawl_and_until_delivery() -> Result<()> {
    let (_d, store) = store().await?;
    let htp = Htp::start().await?;
    let (r, id) = hand_out(&htp);
    let task = Task::start(&store, &htp, fast());
    htp.wait("report", 1).await;
    assert_eq!(store.claim().await?.unwrap().request_id, r.request_id);
    // Errors on "still working" never stop the crawl.
    htp.set(|s| {
        s.report.next.extend([
            status(401),
            status(503),
            html(),
            ok(r#"{"continue":"no"}"#),
            ok("[false]"),
            ok("{}"),
        ]);
    });
    htp.more("report", 10).await;
    assert_eq!(view(&store, &id).await?.state, "running");
    store.release(&id).await?;
    save_report(&store, &r, "completed").await?;
    let (_, _, sha, _) = store.pending().await?.unwrap();
    htp.more("report", 3).await;
    assert_eq!(scan_column(&store, &id).await, "open");
    store.delivered(&id, &sha).await?;
    closed(&store, &id).await;
    let reports = htp.count("report");
    htp.more("claim", 3).await;
    assert_eq!(htp.count("report"), reports);
    assert_eq!(htp.count("fail"), 0);
    task.stop().await
}

#[tokio::test]
async fn an_error_on_still_working_does_not_delay_the_next_one() -> Result<()> {
    let (_d, store) = store().await?;
    let htp = Htp::start().await?;
    hand_out(&htp);
    htp.set(|s| s.report = Route::always(status(503)));
    let timing = ScanTiming {
        idle: Duration::from_secs(600),
        max_backoff: Duration::from_secs(600),
        ..fast()
    };
    let task = Task::start(&store, &htp, timing);
    htp.wait("report", 5).await;
    task.stop().await
}

#[tokio::test]
async fn continue_false_stops_the_scan_and_the_next_claim_follows() -> Result<()> {
    let (_d, store) = store().await?;
    let htp = Htp::start().await?;
    let (_, id) = hand_out(&htp);
    let (next, next_id) = hand_out(&htp);
    let task = Task::start(&store, &htp, fast());
    htp.wait(&format!("report {id}"), 1).await;
    // A crawl that never looks whether it was cancelled.
    assert_eq!(
        store.claim().await?.map(|r| r.request_id.to_string()),
        Some(id.clone())
    );
    htp.set(|s| s.report.next.push_back(ok(r#"{"continue":false}"#)));
    htp.wait("claim", 2).await;
    htp.wait(&format!("report {next_id}"), 1).await;
    assert_eq!(view(&store, &id).await?.state, "cancelled");
    assert_eq!(scan_column(&store, &id).await, "closed");
    // Nothing more is said about it.
    let reports = htp.count(&format!("report {id}"));
    htp.more(&format!("report {next_id}"), 3).await;
    assert_eq!(htp.count(&format!("report {id}")), reports);
    assert_eq!(store.claim().await?, Some(next));
    task.stop().await
}

async fn failed_scan(store: &Store, htp: &Htp, code: JobErrorCode) -> Result<String> {
    let (_, id) = hand_out(htp);
    htp.wait("report", 1).await;
    store.claim().await?.unwrap();
    store.fail_with(&id, code).await?;
    Ok(id)
}

#[tokio::test]
async fn a_local_failure_is_reported_until_htp_answers() -> Result<()> {
    let (_d, store) = store().await?;
    let htp = Htp::start().await?;
    // An answer of 200 that is not HTP's does not count either.
    htp.set(|s| s.fail.next.extend([status(503), status(503), html()]));
    let task = Task::start(&store, &htp, fast());
    let id = failed_scan(&store, &htp, JobErrorCode::ReportByteLimit).await?;
    closed(&store, &id).await;
    let sent = format!("fail {id} report_byte_limit");
    assert_eq!(htp.fails(), vec![sent; 4]);
    htp.more("claim", 1).await;
    task.stop().await
}

#[tokio::test]
async fn a_report_htp_is_too_slow_for_is_reported_and_the_next_claim_follows() -> Result<()> {
    let (_d, store) = store().await?;
    let htp = Htp::start().await?;
    let task = Task::start(&store, &htp, fast());
    let (r, id) = hand_out(&htp);
    htp.wait("report", 1).await;
    save_report(&store, &r, "completed").await?;
    send(&answering(&[TOO_SLOW[0]]).await?, &store, 5).await?;
    closed(&store, &id).await;
    assert_eq!(htp.fails(), [format!("fail {id} report_upload_timeout")]);
    htp.more("claim", 1).await;
    task.stop().await
}

async fn sql(store: &Store, statement: &'static str) -> Result<()> {
    sqlx::raw_sql(statement).execute(&store.0).await?;
    Ok(())
}

const NO_NEW_JOBS: &str =
    "CREATE TRIGGER broken BEFORE INSERT ON jobs BEGIN SELECT RAISE(ABORT,'private detail'); END";

#[tokio::test]
async fn a_claimed_scan_that_could_not_be_saved_is_kept() -> Result<()> {
    let (_d, store) = store().await?;
    let htp = Htp::start().await?;
    sql(&store, NO_NEW_JOBS).await?;
    let (r, id) = hand_out(&htp);
    let timing = ScanTiming {
        idle: ms(200),
        max_backoff: ms(400),
        ..fast()
    };
    let task = Task::start(&store, &htp, timing);
    htp.wait("claim", 1).await;
    tokio::time::sleep(ms(100)).await;
    assert_eq!(job_count(&store).await?, 0);
    sql(&store, "DROP TRIGGER broken").await?;
    htp.wait(&format!("report {id}"), 1).await;
    assert_eq!(htp.count("claim"), 1, "HTP was not asked again");
    assert_eq!(store.claim().await?, Some(r));
    // Once saved it is forgotten: it does not come back after it ended.
    store.fail_with(&id, JobErrorCode::StoreError).await?;
    closed(&store, &id).await;
    htp.more("claim", 2).await;
    assert_eq!(scan_column(&store, &id).await, "closed");
    task.stop().await
}

/// HTP counts how often it hands a scan out, so a scan that can never be saved
/// has to go back to it at some point.
#[tokio::test]
async fn a_scan_that_can_never_be_saved_is_asked_for_again() -> Result<()> {
    let (_d, store) = store().await?;
    let htp = Htp::start().await?;
    sql(&store, NO_NEW_JOBS).await?;
    htp.set(|s| s.claim = Route::always(scan(&request(5, 0))));
    let task = Task::start(&store, &htp, fast());
    htp.wait("claim", 3).await;
    assert_eq!(htp.count("fail"), 0);
    task.stop().await
}

#[tokio::test]
async fn a_stop_that_could_not_be_saved_is_asked_for_at_the_next_poll() -> Result<()> {
    let (_d, store) = store().await?;
    let htp = Htp::start().await?;
    let (_, id) = hand_out(&htp);
    sql(&store, "CREATE TRIGGER broken BEFORE UPDATE ON jobs WHEN NEW.scan='closed' BEGIN SELECT RAISE(ABORT,'private detail'); END").await?;
    htp.set(|s| s.report = Route::always(ok(r#"{"continue":false}"#)));
    let timing = ScanTiming {
        heartbeat: Duration::from_secs(600),
        ..fast()
    };
    let task = Task::start(&store, &htp, timing);
    htp.wait("report", 3).await;
    assert_eq!(scan_column(&store, &id).await, "open");
    sql(&store, "DROP TRIGGER broken").await?;
    closed(&store, &id).await;
    assert_eq!(view(&store, &id).await?.state, "cancelled");
    task.stop().await
}

#[tokio::test]
async fn a_store_error_does_not_end_the_task() -> Result<()> {
    let (_d, store) = store().await?;
    let htp = Htp::start().await?;
    let (r, id) = hand_out(&htp);
    let task = Task::start(&store, &htp, fast());
    htp.wait("report", 1).await;
    sql(&store, "ALTER TABLE jobs RENAME TO gone").await?;
    tokio::time::sleep(ms(100)).await;
    sql(&store, "ALTER TABLE gone RENAME TO jobs").await?;
    htp.more(&format!("report {id}"), 3).await;
    assert_eq!(store.claim().await?, Some(r));
    task.stop().await
}

#[tokio::test]
async fn still_working_goes_on_while_a_failure_cannot_be_reported() -> Result<()> {
    let (_d, store) = store().await?;
    let htp = Htp::start().await?;
    htp.set(|s| s.fail = Route::always(status(503)));
    let timing = ScanTiming {
        idle: ms(500),
        max_backoff: Duration::from_secs(600),
        ..fast()
    };
    let task = Task::start(&store, &htp, timing);
    let id = failed_scan(&store, &htp, JobErrorCode::StoreError).await?;
    htp.wait("fail", 1).await;
    htp.more("report", 5).await;
    assert_eq!(scan_column(&store, &id).await, "open");
    // HTP can still end the scan.
    htp.set(|s| s.report = Route::always(ok(r#"{"continue":false}"#)));
    closed(&store, &id).await;
    task.stop().await
}

#[tokio::test]
async fn a_code_htp_cannot_take_is_sent_as_crawl_internal_error() -> Result<()> {
    let (_d, store) = store().await?;
    let htp = Htp::start().await?;
    let task = Task::start(&store, &htp, fast());
    // A saved text that is not a code is never sent.
    let (_, id) = hand_out(&htp);
    htp.wait("report", 1).await;
    store.claim().await?.unwrap();
    sqlx::query("UPDATE jobs SET state='failed',error='Not a code!' WHERE id=?")
        .bind(&id)
        .execute(&store.0)
        .await?;
    closed(&store, &id).await;
    assert_eq!(htp.fails(), [format!("fail {id} crawl_internal_error")]);
    // A code that HTP refuses is replaced.
    htp.set(|s| {
        s.calls.clear();
        s.fail.next.push_back(status(400));
    });
    let id = failed_scan(&store, &htp, JobErrorCode::StoreError).await?;
    closed(&store, &id).await;
    assert_eq!(
        htp.fails(),
        [
            format!("fail {id} store_error"),
            format!("fail {id} crawl_internal_error")
        ]
    );
    task.stop().await
}

#[tokio::test]
async fn an_invalid_request_is_failed_with_invalid_scan_request() -> Result<()> {
    let (_d, store) = store().await?;
    let stored = request(5, 0);
    store.submit(&stored).await?;
    assert!(store.cancel(&stored.request_id.to_string()).await?);
    let htp = Htp::start().await?;
    let mut no_pages = request(5, 0);
    no_pages.max_pages = 0;
    let mut plain = request(5, 0);
    plain.url = "http://site.invalid/".parse()?;
    let mut conflict = stored.clone();
    conflict.max_pages = 6;
    htp.set(|s| {
        s.claim
            .next
            .extend([&no_pages, &plain, &conflict].map(scan));
        s.fail.next.push_back(status(503));
    });
    let task = Task::start(&store, &htp, fast());
    htp.wait("fail", 4).await;
    htp.more("claim", 3).await;
    let sent = |r: &CrawlRequest| format!("fail {} invalid_scan_request", r.request_id);
    assert_eq!(
        htp.fails(),
        [
            sent(&no_pages),
            sent(&no_pages),
            sent(&plain),
            sent(&conflict)
        ]
    );
    assert_eq!(job_count(&store).await?, 1, "no job created");
    assert_eq!(store.open_scan().await?, None);
    task.stop().await
}

#[tokio::test]
async fn a_refusal_that_htp_never_takes_does_not_stop_the_claims() -> Result<()> {
    let (_d, store) = store().await?;
    let htp = Htp::start().await?;
    let mut bad = request(5, 0);
    bad.max_pages = 0;
    htp.set(|s| {
        s.claim.next.push_back(scan(&bad));
        s.fail = Route::always(status(503));
    });
    let task = Task::start(&store, &htp, fast());
    htp.wait("claim", 3).await;
    assert_eq!(htp.count("fail"), 3);
    task.stop().await
}

#[tokio::test]
async fn html_with_status_200_is_an_error_not_a_stop() -> Result<()> {
    let (_d, store) = store().await?;
    let htp = Htp::start().await?;
    // A valid scan in too long an answer is not read.
    let padded = format!("{}{}", " ".repeat(17 * 1024), scan(&request(5, 0)).1);
    htp.set(|s| {
        s.claim
            .next
            .extend([html(), ok(r#"{"request_id":1}"#), ok(&padded)]);
        s.report = Route::always(html());
    });
    let (_, id) = hand_out(&htp);
    let task = Task::start(&store, &htp, fast());
    htp.wait("report", 5).await;
    assert_eq!(htp.count("claim"), 4);
    assert_eq!(htp.count("fail"), 0);
    assert_eq!(view(&store, &id).await?.state, "queued");
    assert_eq!(scan_column(&store, &id).await, "open");
    task.stop().await
}

#[tokio::test]
async fn a_restart_resumes_the_open_scan_without_a_new_claim() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("s.sqlite");
    let path = path.to_str().unwrap();
    let r = request(5, 0);
    let id = r.request_id.to_string();
    let store = Store::open(path).await?;
    store.submit_scan(&r).await?;
    store.claim().await?.unwrap();
    store.0.close().await;
    let store = Store::open(path).await?;
    store.recover().await?;
    let htp = Htp::start().await?;
    let task = Task::start(&store, &htp, fast());
    htp.wait(&format!("report {id}"), 3).await;
    assert_eq!(htp.count("claim"), 0);
    task.stop().await
}

#[tokio::test]
async fn stop_is_noticed_during_a_request_and_a_wait() -> Result<()> {
    let (_d, store) = store().await?;
    let htp = Htp::start().await?;
    htp.set(|s| s.claim_delay = Duration::from_secs(600));
    let task = Task::start(&store, &htp, fast());
    htp.wait("claim", 1).await;
    // The client gives up after 10 s, so this is the stop, not the time limit.
    let asked = Instant::now();
    task.stop().await?;
    assert!(asked.elapsed() < Duration::from_secs(5));

    htp.set(|s| s.claim_delay = Duration::ZERO);
    let slow = ScanTiming {
        poll: Duration::from_secs(600),
        ..fast()
    };
    let task = Task::start(&store, &htp, slow);
    htp.more("claim", 1).await;
    task.stop().await
}

#[tokio::test]
async fn client_errors_name_neither_the_address_nor_the_token() -> Result<()> {
    let htp = Htp::start().await?;
    htp.set(|s| {
        s.claim = Route::always(status(503));
    });
    let unreachable = ScanClient::new("http://127.0.0.1:1/scans".parse()?, TOKEN.into())?;
    for client in [htp.client(), unreachable] {
        let error = client.claim().await.unwrap_err();
        let text = format!("{error:#} {error:?}");
        assert!(
            !text.contains("127.0.0.1") && !text.contains(TOKEN),
            "{text}"
        );
    }
    assert!(ScanClient::new(htp.base.clone(), "short".into()).is_err());
    Ok(())
}

/// `serve` itself: `HTP_SCANS_URL` starts the task and closes `POST /v1/runs`.
#[cfg(feature = "local-e2e")]
#[tokio::test]
async fn serve_takes_scans_from_htp_scans_url() -> Result<()> {
    struct Serve(std::process::Child);
    impl Drop for Serve {
        fn drop(&mut self) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }
    let dir = tempfile::tempdir()?;
    let htp = Htp::start().await?;
    let address = std::net::TcpListener::bind("127.0.0.1:0")?.local_addr()?;
    let _serve = Serve(
        std::process::Command::new(env!("CARGO_BIN_EXE_seosmith"))
            .env_clear()
            .env("SEOSMITH_API_TOKEN", TOKEN)
            .env("HTP_INGEST_URL", "http://127.0.0.1:1/ingest")
            .env("HTP_INGEST_TOKEN", TOKEN)
            .env("HTP_SCANS_URL", htp.base.as_str())
            .arg("--database")
            .arg(dir.path().join("db.sqlite"))
            .args(["serve", "--bind", &address.to_string()])
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()?,
    );
    htp.wait("claim", 1).await;
    let client = reqwest::Client::builder().no_proxy().build()?;
    let submit = client
        .post(format!("http://{address}/v1/runs"))
        .bearer_auth(TOKEN)
        .json(&request(5, 0));
    eventually(|| async {
        let answer = submit.try_clone().unwrap().send().await;
        answer.is_ok_and(|a| a.status() == 409)
    })
    .await;
    Ok(())
}
