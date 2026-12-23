# Seosmith

Rust technical SEO auditing backend for HTP. No frontend, MySQL, browser runtime,
paid API, or SaaS subscription is required. A single binary provides a durable
crawl queue, HTTP API, audit rules, and an outbound HTP delivery worker. HTP owns
user authentication, website ownership, the UI, and long-term report history.

## Implemented

- HTTP(S) crawling with exact-host scope, fragment normalization, URL deduplication,
  robots.txt, sitemap indexes, namespaced/gzipped sitemaps and optional external
  link observations. Redirect targets are queued explicitly; automatic HTTP
  redirects are disabled.
- HTML metadata, headings, links, images, canonical/hreflang relationships,
  indexability directives, status/redirect problems, duplicated content/metadata,
  sitemap inconsistencies, forms, basic security headers and performance hints.
- Canonical/hreflang target discovery, meta-refresh redirects, responsive images,
  scripts/styles/media/preloads and recursive CSS dependency observations, including
  public CDN resources. Separate resource budgets and typed relationship coverage.
- Bounded JSON-LD and nested microdata extraction, repeated Open Graph/Twitter
  metadata, declared character encodings, header hreflang/canonical fallback,
  BCP47 validation, and multi-target finding evidence. See [extraction contract](docs/EXTRACTION.md).
  `seosmith rules` emits the authoritative versioned rule catalog.
- SQLite/WAL jobs, frontier checkpoints, exclusive process lock, cancellation,
  restart recovery, immutable reports and idempotent job submission.
- **Push into HTP:** persist report before sending, reuse delivery IDs on retries,
  exponential backoff, exact SHA-256 receipts, and retain unacknowledged results.
- Private authenticated API, credential files, per-request DNS checking and IP
  pinning, private/metadata/transition-network denial, response size limits,
  per-origin request delays and explicit partial-coverage reporting.

This is an HTP-oriented implementation of SEOnaut's audit concepts, not a claim
of byte-for-byte behavioral parity. See [coverage and limits](docs/COVERAGE.md)
and [upstream attribution](docs/ATTRIBUTION.md).

## Build and verify

Rust 1.98.1 (edition 2024), a C compiler and normal Cargo build prerequisites:

```sh
cargo fmt --all --check
cargo clippy --locked --all-targets -- -D warnings
cargo test --locked --all-targets
cargo build --locked --release
```

Tests use deterministic fixture websites and local HTTP receivers; they do not
crawl a real client's website or deliver to production HTP. The library exposes
an injectable `Transport` for crawler tests; the production transport always
checks public addresses.

## One-off audit

Create `request.json` (use your actual HTP website UUID):

```json
{
  "request_id": "b2a844c8-5bc9-49e5-bcf0-8fd1407d69f4",
  "website_id": "4822f25e-af3c-4c60-a8c6-31bd99d2acda",
  "binding_generation": 1,
  "url": "https://example.com/",
  "max_pages": 500,
  "max_resources": 500,
  "max_duration_seconds": 1800,
  "delay_ms": 1000,
  "check_external_links": false
}
```

```sh
seosmith --database data/manual.sqlite crawl --request request.json > report.json
```

Use a fresh request UUID for each intended audit. Reusing the UUID with different
configuration fails. The CLI prints a report and persists it; automatic delivery
runs in `serve` mode. Use a dedicated database for isolated CLI audits.

## Agent operations (Wave 0)

The new `seosmith operations capabilities` command detects bounded standalone
start/status/cancel/report/export support. These operations require no HTP
credentials and use an isolated absolute database path per immutable request.
See the [operation contract and executable invocation guidance](docs/operations/README.md)
and [adapter decision](docs/operations/DESIGN.md). Older binaries do not have
these commands; hosts must detect capabilities first.

## Service configuration

```text
SEOSMITH_DB=/data/seosmith.sqlite
SEOSMITH_BIND=0.0.0.0:8080
SEOSMITH_API_TOKEN_FILE=/run/secrets/api-token
HTP_INGEST_URL=https://htp-api.hatchtech.dev/integrations/seosmith/audits
HTP_INGEST_TOKEN_FILE=/run/secrets/htp-token
```

Tokens must have at least 32 characters. `_FILE` takes precedence over the same
variable without `_FILE`. Never commit these files. The API credential is distinct
from the HTP ingestion credential. HTTPS is mandatory for the configured HTP
endpoint. HTTP proxy environment variables and delivery redirects are ignored.

```sh
seosmith serve
```

One service instance has one HTP ingestion credential. Without `HTP_SCANS_URL` it
is provisioned for one HTP website; use separate instances/state volumes for
independently scoped website credentials. With it, one worker credential serves
every website (see "Taking scans from HTP"). The API credential is for a trusted
backend/operator, not HTP end users. HTP must authorize any requested website
before submitting a job.

## HTTP API

All `/v1` endpoints require `Authorization: Bearer <SEOSMITH_API_TOKEN>`.
Requests and reports are JSON; protected responses have `Cache-Control: no-store`.

| Method | Route | Behavior |
| --- | --- | --- |
| POST | `/v1/runs` | Submit the CrawlRequest above; 202 also for an identical retry; 409 for conflict/full queue, or while `HTP_SCANS_URL` is set |
| GET | `/v1/runs/{request_id}` | Crawl state, delivery state, attempts and sanitized error |
| GET | `/v1/runs/{request_id}/report` | Immutable complete report, or 404 when not available |
| POST | `/v1/runs/{request_id}/cancel` | Cancel queued/running work; completed runs are not cancelled |
| GET | `/v1/rules` | Rule IDs, descriptions and severities |
| GET | `/health/live` | Process liveness, no credential |
| GET | `/health/ready` | SQLite readiness, no credential |

Only one crawl runs at a time, while the delivery worker runs independently. Job
submission is limited to 100 queued/running/unacknowledged-report jobs. Page limits
are 1..20,000; a separate `max_resources` budget (0..20,000, default 500) covers
assets and external link observations. Resources do not consume the page budget. Deadlines 10..7200
seconds, and request delays 1000..60000ms. A deadline counts crawl time only,
not downtime between restarts. Fetching is HTTP only; scripts and form actions are never run.

## HTP push protocol

HTP implements `POST /integrations/seosmith/audits`; expanded evidence support was
merged in [HTP PR #4](https://github.com/hatchertechnology/htp/pull/4) and deployed.
HTP owns receiver source/migrations. The [integration notes](integrations/htp)
identify the older bootstrap snapshot and explain how to verify real collector
reports against the current HTP receiver without production access.

Each push uses the scoped HTP bearer credential and `Idempotency-Key: <request_id>`:

```json
{
  "delivery_id": "b2a844c8-5bc9-49e5-bcf0-8fd1407d69f4",
  "sha256": "<lowercase SHA-256 of the exact UTF-8 report_json bytes>",
  "report_json": "<serialized Report JSON string>"
}
```

The report includes schema/engine/ruleset versions, original request, timestamps,
terminal outcome, stop reason, coverage flag, page metadata and stable findings.
JSON is carried as a string so hashing is independent of the receiver's JSON
serializer. HTP acknowledges only after durable persistence:

```json
{
  "delivery_id": "b2a844c8-5bc9-49e5-bcf0-8fd1407d69f4",
  "sha256": "<same digest>",
  "accepted": true
}
```

A 413 for a report exceeding HTP’s 4,952,756-byte decoded UTF-8 limit marks
delivery `rejected` with `htp_report_limit`. The original report remains available;
reduce the audit scope and submit a new request ID. This includes retries of older
oversized reports. Deploy the receiver limit before relying on this behavior.
Other HTTP errors, timeouts, redirects, oversized receipts, incorrect ID/digest or
`accepted: false` leaves the report pending. Backoff grows from 30 seconds to one
hour. A failed delivery never triggers another crawl. Reports are limited to
16 MiB; oversized results stay checkpointed and require a smaller audit scope.
Acknowledged local details expire after 30 days; compact idempotency records stay.
The details of a scan that HTP asked for (below) expire 30 days after it was closed,
however it ended. Other pending and rejected delivery data is never automatically
expired. Rejected reports do
not count against the delivery queue limit, but still consume storage; monitor the
volume quota.

The report of a scan that HTP asked for (below) is an exception to the retries: it
is given up after 30 failed sends, about 24 hours, and the scan is reported as
failed with `htp_delivery_expired`. When HTP was reached but took too long over the
report (503 with `body_timeout`, `validation_timeout` or `commit_timeout`), it is
given up at the fifth such answer, after about 8 minutes, with
`report_upload_timeout`, and HTP makes the site's next scan smaller.

## Taking scans from HTP

HTP can keep the queue of website scans. Set `HTP_SCANS_URL` to turn this on in
`serve`:

```text
HTP_SCANS_URL=https://htp-api.hatchtech.dev/integrations/seosmith/scans
```

It uses the `HTP_INGEST_TOKEN` credential and HTTPS only, and follows no
redirect. All requests go out from Seosmith; HTP needs no connection to it.

- When nothing is queued, running or undelivered, Seosmith asks for a scan every
  30 seconds. The scan is saved before it starts.
- Until the report is accepted or refused, it sends "still working" every 60
  seconds. If HTP answers that the scan must stop, the crawl is cancelled and the
  report is not sent.
- A failure is reported to HTP with its fixed error code until HTP answers.
- After an error, asking for a scan and reporting a failure slow down to once every
  5 minutes at most. "Still working" keeps its 60 seconds.

While the setting is present, HTP owns the queue: `POST /v1/runs` answers 409
`{"error":"queue_owned_by_htp"}`. The status, report and cancel routes stay. To
turn the feature off, unset `HTP_SCANS_URL` and restart.

Without `HTP_SCANS_URL`, scheduling submits jobs through the private API. An HTP
that has the scan queue refuses the schema 4 reports of such jobs with a final 409,
because none of its scans is running for them.
Seosmith exposes no public crawl API and has no scheduler of its own.

## Thor deployment

[deploy/thor/](deploy/thor/) contains the `htp-prod` Thor deployment and
[deploy/thor-application.yaml](deploy/thor-application.yaml) its manually synced
Argo application. [deploy/kubernetes.yaml](deploy/kubernetes.yaml) is a generic
example, not the Thor configuration.

Before applying through Argo:

1. Build/publish the image and pin its verified digest in the manifest.
2. Confirm Thor capacity; create a dedicated ZFS dataset and static 10 GiB Retain
   PV named `seosmith-state`, node affinity to Thor and ownership for UID 10001.
3. Create `seosmith-credentials` through SOPS with keys `api-token` and `htp-token`.
4. Deploy/provision the HTP receiver and matching website/generation/token hash.
5. Verify DNS selectors, CNI enforcement and required egress. The example permits
   public IPv4 HTTP(S); IPv6-only sites need a reviewed matching egress policy.
6. Use the private Tailscale route and `tailscale` namespace / proxy pod selectors
   in `deploy/thor/`; verify generated proxy labels and tailnet access. Do not
   label a namespace `seosmith-access=true` for the Thor deployment.
7. Back up SQLite consistently using its backup API or stop the service for a
   coordinated database/WAL copy; do not copy the main SQLite file alone live.
8. Test interrupted crawl recovery, HTP outage recovery, restore, and negative
   private-network fetches before scheduling real client sites.

A retained volume is not a backup. This single-node design is not highly available.
