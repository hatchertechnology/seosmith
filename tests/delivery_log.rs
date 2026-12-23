//! What the delivery loop logs when it gives a report up. A test binary of its
//! own, with one test, for the reason given in `scans_log.rs`.
use anyhow::Result;
use axum::{Router, http::StatusCode, routing::post};
use seosmith::{delivery::Delivery, model::Report, store::Store};
use std::sync::{Arc, Mutex};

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

#[tokio::test]
async fn an_abandoned_report_is_logged_with_the_code_that_was_saved() -> Result<()> {
    let log = Log::default();
    let writer = log.clone();
    tracing::subscriber::set_global_default(
        tracing_subscriber::fmt()
            .with_ansi(false)
            .with_writer(move || writer.clone())
            .finish(),
    )?;
    let app = Router::new().route(
        "/policy-audits",
        post(|| async {
            (
                StatusCode::SERVICE_UNAVAILABLE,
                r#"{"error":"commit_timeout"}"#,
            )
        }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let slow = format!("http://{}/policy-audits", listener.local_addr()?);
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let nobody = "http://127.0.0.1:1/policy-audits".to_owned();

    // Failures and too slow answers so far, who answers now, and the outcome.
    for (attempts, slow_answers, url, code) in [
        (29, 0, &slow, "htp_delivery_expired"),
        (29, 4, &slow, "report_upload_timeout"),
        (4, 4, &slow, "report_upload_timeout"),
        (29, 4, &nobody, "htp_delivery_expired"),
    ] {
        let dir = tempfile::tempdir()?;
        let store = Store::open(dir.path().join("s.sqlite").to_str().unwrap()).await?;
        let mut report: Report =
            serde_json::from_str(include_str!("../fixtures/contracts/legacy.json"))?;
        report.request.request_id = uuid::Uuid::new_v4();
        store.submit_scan(&report.request).await?;
        store.claim().await?.unwrap();
        store.finish(&report).await?;
        sqlx::query("UPDATE jobs SET attempts=?,slow_answers=?")
            .bind(attempts)
            .bind(slow_answers)
            .execute(&store.0)
            .await?;
        log.0.lock().unwrap().clear();
        let delivery = Delivery::new(url.parse()?, "t".repeat(32))?;
        assert!(delivery.tick(&store).await?);
        let saved: String = sqlx::query_scalar("SELECT error FROM jobs")
            .fetch_one(&store.0)
            .await?;
        assert_eq!(saved, code);
        let text = String::from_utf8(log.0.lock().unwrap().clone())?;
        assert!(
            text.contains("HTP delivery abandoned") && text.contains(&format!("code=\"{code}\"")),
            "{code}: {text}"
        );
    }
    Ok(())
}
