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
struct Log(Arc<Mutex<Vec<(Instant, String)>>>);
impl std::io::Write for Log {
    /// Called once for each line.
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        let line = String::from_utf8(bytes.to_vec()).unwrap();
        self.0.lock().unwrap().push((Instant::now(), line));
        Ok(bytes.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}
impl Log {
    fn text(&self) -> String {
        let lines = self.0.lock().unwrap();
        lines.iter().map(|(_, line)| line.as_str()).collect()
    }
    fn times(&self, words: &str) -> Vec<Instant> {
        let lines = self.0.lock().unwrap();
        let with = lines.iter().filter(|(_, line)| line.contains(words));
        with.map(|(at, _)| *at).collect()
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
    // It is not silent for ever, but the polls in between, 10 ms apart, are not
    // logged. Only the lines' own times count, so a late test task is no failure.
    log.wait(failed, 2).await;
    let times = log.times(failed);
    assert!(times[1] - times[0] >= timing.max_backoff, "{}", log.text());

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
