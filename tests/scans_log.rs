//! What the scan task logs about a store error. A test binary of its own, with
//! one test: `tracing` remembers per process whether a log line is wanted, so
//! tests without a subscriber would switch these lines off.
use anyhow::Result;
use seosmith::{
    scans::{ScanClient, ScanTiming, run_scans},
    store::Store,
};
use std::{
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};
use tokio::sync::watch;

#[derive(Clone, Default)]
struct Log(Arc<Mutex<Vec<u8>>>);
impl std::io::Write for Log {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(bytes);
        Ok(bytes.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}
impl Log {
    fn text(&self) -> String {
        String::from_utf8(self.0.lock().unwrap().clone()).unwrap()
    }
    fn count(&self, words: &str) -> usize {
        self.text().matches(words).count()
    }
    async fn wait(&self, words: &str, n: usize) {
        let deadline = Instant::now() + Duration::from_secs(30);
        while self.count(words) < n {
            assert!(Instant::now() < deadline, "{}", self.text());
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    }
}

#[tokio::test]
async fn a_lasting_store_error_is_logged_once_by_its_kind() -> Result<()> {
    let log = Log::default();
    let writer = log.clone();
    tracing::subscriber::set_global_default(
        tracing_subscriber::fmt()
            .with_ansi(false)
            .with_writer(move || writer.clone())
            .finish(),
    )?;
    let dir = tempfile::tempdir()?;
    let store = Store::open(dir.path().join("s.sqlite").to_str().unwrap()).await?;
    let rename = async |sql: &'static str| sqlx::raw_sql(sql).execute(&store.0).await;
    rename("ALTER TABLE jobs RENAME TO private_detail").await?;

    let client = ScanClient::new("http://127.0.0.1:1/scans".parse()?, "t".repeat(32))?;
    let timing = ScanTiming {
        poll: Duration::from_millis(10),
        heartbeat: Duration::from_millis(10),
        idle: Duration::from_millis(1),
        max_backoff: Duration::from_millis(400),
    };
    let (stop, stopped) = watch::channel(false);
    let task = tokio::spawn(run_scans(store.clone(), client, timing, stopped));
    let failed = "scan queue step failed reason=\"store_error\"";
    log.wait(failed, 1).await;
    // Some twenty more polls fail.
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert_eq!(log.count(failed), 1, "{}", log.text());
    // It is not silent for ever either.
    log.wait(failed, 2).await;

    // The store works again, so the next failure is a new one.
    rename("ALTER TABLE private_detail RENAME TO jobs").await?;
    log.wait("HTP could not be reached", 1).await;
    let before = log.count(failed);
    rename("ALTER TABLE jobs RENAME TO private_detail").await?;
    log.wait(failed, before + 1).await;

    stop.send(true)?;
    task.await?;
    let text = log.text();
    assert!(
        !text.contains("private_detail") && !text.contains("no such table"),
        "{text}"
    );
    Ok(())
}
