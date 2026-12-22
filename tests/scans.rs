//! HTP scans: working time and starts are counted per job.
use anyhow::Result;
use seosmith::{
    crawler,
    families::types::CaptureMode,
    fetch::{Response, Transport},
    model::Page,
    store::Store,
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
