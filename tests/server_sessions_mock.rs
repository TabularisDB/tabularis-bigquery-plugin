//! Server Sessions RPC behaviour against a mocked BigQuery REST API.

mod support;

use std::time::Duration;

use bigquery_plugin::server::serve;
use serde_json::{json, Value};
use support::{call, mock_connection, queries, query_value, result};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use wiremock::matchers::{method, path, query_param};
use wiremock::{Mock, MockServer, ResponseTemplate};

const JOBS: &str = "/bigquery/v2/projects/p/jobs";
const QUERIES: &str = "/bigquery/v2/projects/p/queries";

fn now_ms() -> u64 {
    u64::try_from(chrono::Utc::now().timestamp_millis()).unwrap_or_default()
}

fn query_job(
    job_id: &str,
    location: Option<&str>,
    user: &str,
    state: &str,
    start_ms: Option<u64>,
    creation_ms: u64,
    sql: &str,
) -> Value {
    let mut job_ref = json!({"projectId": "p", "jobId": job_id});
    if let Some(loc) = location {
        job_ref["location"] = json!(loc);
    }
    let mut stats = json!({"creationTime": creation_ms.to_string()});
    if let Some(start) = start_ms {
        stats["startTime"] = json!(start.to_string());
    }
    json!({
        "jobReference": job_ref,
        "user_email": user,
        "state": state,
        "status": {"state": state},
        "statistics": stats,
        "configuration": {
            "jobType": "QUERY",
            "query": {
                "query": sql,
                "defaultDataset": {"projectId": "p", "datasetId": "analytics"}
            }
        }
    })
}

async fn read_line(
    lines: &mut tokio::io::Lines<BufReader<tokio::io::ReadHalf<tokio::io::DuplexStream>>>,
) -> Option<Value> {
    tokio::time::timeout(Duration::from_secs(10), lines.next_line())
        .await
        .expect("response within 10 s")
        .unwrap()
        .map(|line| serde_json::from_str(&line).unwrap())
}

#[tokio::test]
async fn list_server_sessions_maps_active_query_jobs_filters_others_and_paginates() {
    let server = MockServer::start().await;
    let now = now_ms();

    Mock::given(method("GET"))
        .and(path(JOBS))
        .and(query_param("allUsers", "true"))
        .and(query_param("projection", "full"))
        .and(query_param("stateFilter", "running"))
        .and(query_param("stateFilter", "pending"))
        .and(wiremock::matchers::query_param_is_missing("pageToken"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "jobs": [
                query_job(
                    "job_running",
                    Some("europe-west1"),
                    "alice@example.com",
                    "RUNNING",
                    Some(now.saturating_sub(15_000)),
                    now.saturating_sub(20_000),
                    "SELECT * FROM events"
                ),
                {
                    "jobReference": {"projectId": "p", "jobId": "job_load", "location": "US"},
                    "user_email": "etl@example.com",
                    "status": {"state": "RUNNING"},
                    "configuration": {
                        "jobType": "LOAD",
                        "load": {"sourceUris": ["gs://bucket/data.parquet"]}
                    }
                }
            ],
            "nextPageToken": "page-2"
        })))
        .mount(&server)
        .await;

    Mock::given(method("GET"))
        .and(path(JOBS))
        .and(query_param("allUsers", "true"))
        .and(query_param("pageToken", "page-2"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "jobs": [
                query_job(
                    "job_pending",
                    Some("US"),
                    "bob@example.com",
                    "PENDING",
                    None,
                    now.saturating_sub(4_000),
                    "SELECT count(*) FROM orders"
                ),
                query_job(
                    "job_done",
                    Some("US"),
                    "done@example.com",
                    "DONE",
                    Some(now.saturating_sub(50_000)),
                    now.saturating_sub(60_000),
                    "SELECT 1"
                )
            ]
        })))
        .mount(&server)
        .await;

    let response = call(
        "list_server_sessions",
        json!({"params": mock_connection(&server)}),
    )
    .await;
    let sessions = result(&response).as_array().unwrap();
    assert_eq!(sessions.len(), 2, "{sessions:?}");

    assert_eq!(sessions[0]["id"], "europe-west1:job_running");
    assert_eq!(sessions[0]["user"], "alice@example.com");
    assert_eq!(sessions[0]["host"], "europe-west1");
    assert_eq!(sessions[0]["database"], "p.analytics");
    assert_eq!(sessions[0]["command"], "QUERY");
    assert_eq!(sessions[0]["state"], "RUNNING");
    assert_eq!(sessions[0]["query"], "SELECT * FROM events");
    assert_eq!(sessions[0]["is_current"], false);
    let running_ms = sessions[0]["duration_ms"].as_u64().unwrap();
    assert!(
        (14_000..=30_000).contains(&running_ms),
        "expected ~15000ms duration, got {running_ms}"
    );

    assert_eq!(sessions[1]["id"], "US:job_pending");
    assert_eq!(sessions[1]["user"], "bob@example.com");
    assert_eq!(sessions[1]["state"], "PENDING");
    assert_eq!(sessions[1]["command"], "QUERY");
    assert_eq!(sessions[1]["is_current"], false);
    let pending_ms = sessions[1]["duration_ms"].as_u64().unwrap();
    assert!(
        (3_000..=15_000).contains(&pending_ms),
        "expected ~4000ms creation fallback duration, got {pending_ms}"
    );
}

#[tokio::test]
async fn list_server_sessions_falls_back_to_all_users_false_on_403() {
    let server = MockServer::start().await;
    let now = now_ms();

    Mock::given(method("GET"))
        .and(path(JOBS))
        .and(query_param("allUsers", "true"))
        .respond_with(ResponseTemplate::new(403).set_body_json(json!({
            "error": {
                "code": 403,
                "message": "Access Denied: User does not have bigquery.jobs.listAll permission",
                "errors": [{"reason": "accessDenied", "message": "Access Denied"}]
            }
        })))
        .expect(1)
        .mount(&server)
        .await;

    Mock::given(method("GET"))
        .and(path(JOBS))
        .and(query_param("allUsers", "false"))
        .and(query_param("projection", "full"))
        .and(query_param("stateFilter", "running"))
        .and(query_param("stateFilter", "pending"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "jobs": [
                query_job(
                    "my_own_job",
                    Some("US"),
                    "me@example.com",
                    "RUNNING",
                    Some(now.saturating_sub(2_000)),
                    now.saturating_sub(2_500),
                    "SELECT 42"
                )
            ]
        })))
        .expect(1)
        .mount(&server)
        .await;

    let response = call(
        "list_server_sessions",
        json!({"params": mock_connection(&server)}),
    )
    .await;
    let sessions = result(&response).as_array().unwrap();
    assert_eq!(sessions.len(), 1);
    assert_eq!(sessions[0]["id"], "US:my_own_job");
    assert_eq!(sessions[0]["user"], "me@example.com");
}

#[tokio::test]
async fn list_server_sessions_surfaces_clear_permission_error_when_fallback_also_returns_403() {
    let server = MockServer::start().await;

    Mock::given(method("GET"))
        .and(path(JOBS))
        .respond_with(ResponseTemplate::new(403).set_body_json(json!({
            "error": {
                "code": 403,
                "message": "Access Denied: bigquery.jobs.list required",
                "errors": [{"reason": "accessDenied", "message": "Access Denied"}]
            }
        })))
        .expect(2)
        .mount(&server)
        .await;

    let response = call(
        "list_server_sessions",
        json!({"params": mock_connection(&server)}),
    )
    .await;
    assert_eq!(response["error"]["code"], -32603);
    let message = response["error"]["message"].as_str().unwrap();
    assert!(message.contains("bigquery.jobs.listAll"), "{message}");
    assert!(message.contains("bigquery.jobs.list"), "{message}");
}

#[tokio::test]
async fn list_server_sessions_tracks_is_current_and_is_not_starved_by_running_query() {
    let server = MockServer::start().await;
    let now = now_ms();

    Mock::given(method("POST"))
        .and(path(QUERIES))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "jobReference": {"projectId": "p", "jobId": "tabularis_running_job", "location": "EU"},
            "jobComplete": false
        })))
        .mount(&server)
        .await;

    Mock::given(method("GET"))
        .and(path(format!("{QUERIES}/tabularis_running_job")))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_json(json!({"jobComplete": false}))
                .set_delay(Duration::from_secs(30)),
        )
        .mount(&server)
        .await;

    Mock::given(method("POST"))
        .and(path(format!("{JOBS}/tabularis_running_job/cancel")))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"job": {}})))
        .mount(&server)
        .await;

    Mock::given(method("GET"))
        .and(path(JOBS))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "jobs": [
                query_job(
                    "tabularis_running_job",
                    Some("EU"),
                    "me@example.com",
                    "RUNNING",
                    Some(now.saturating_sub(5_000)),
                    now.saturating_sub(6_000),
                    "SELECT * FROM huge_table"
                ),
                query_job(
                    "external_job",
                    Some("US"),
                    "other@example.com",
                    "RUNNING",
                    Some(now.saturating_sub(10_000)),
                    now.saturating_sub(11_000),
                    "SELECT * FROM other_table"
                )
            ]
        })))
        .mount(&server)
        .await;

    let (host, plugin) = tokio::io::duplex(64 * 1024);
    let (plugin_read, plugin_write) = tokio::io::split(plugin);
    let serving = tokio::spawn(serve(BufReader::new(plugin_read), plugin_write));
    let (host_read, mut host_write) = tokio::io::split(host);
    let mut lines = BufReader::new(host_read).lines();

    let query_req = json!({
        "jsonrpc": "2.0",
        "method": "execute_query",
        "id": 10,
        "params": {
            "params": mock_connection(&server),
            "query": "SELECT * FROM huge_table",
            "limit": 10,
            "page": 1
        }
    });
    host_write
        .write_all(format!("{query_req}\n").as_bytes())
        .await
        .unwrap();

    // Wait briefly for POST /queries to register the active job.
    tokio::time::sleep(Duration::from_millis(150)).await;

    let list_req = json!({
        "jsonrpc": "2.0",
        "method": "list_server_sessions",
        "id": 11,
        "params": {"params": mock_connection(&server)}
    });
    host_write
        .write_all(format!("{list_req}\n").as_bytes())
        .await
        .unwrap();

    // `list_server_sessions` must respond promptly while `execute_query` is still blocked.
    let list_resp = read_line(&mut lines).await.unwrap();
    assert_eq!(list_resp["id"], 11);
    let sessions = result(&list_resp).as_array().unwrap();
    assert_eq!(sessions.len(), 2);
    assert_eq!(sessions[0]["id"], "EU:tabularis_running_job");
    assert_eq!(sessions[0]["is_current"], true);
    assert_eq!(sessions[1]["id"], "US:external_job");
    assert_eq!(sessions[1]["is_current"], false);

    // Cancel the running query and verify it is untracked afterwards.
    let cancel_notif = json!({"jsonrpc": "2.0", "method": "cancel", "params": {"id": 10}});
    host_write
        .write_all(format!("{cancel_notif}\n").as_bytes())
        .await
        .unwrap();
    let cancelled_resp = read_line(&mut lines).await.unwrap();
    assert_eq!(cancelled_resp["id"], 10);

    let list_after = json!({
        "jsonrpc": "2.0",
        "method": "list_server_sessions",
        "id": 12,
        "params": {"params": mock_connection(&server)}
    });
    host_write
        .write_all(format!("{list_after}\n").as_bytes())
        .await
        .unwrap();
    let after_resp = read_line(&mut lines).await.unwrap();
    assert_eq!(after_resp["id"], 12);
    let sessions_after = result(&after_resp).as_array().unwrap();
    assert_eq!(sessions_after[0]["is_current"], false);

    host_write.shutdown().await.unwrap();
    drop(host_write);
    serving.await.unwrap();
}

#[tokio::test]
async fn cancel_server_session_validates_session_id_before_any_auth_or_http_call() {
    let server = MockServer::start().await;
    // Deliberately use an invalid auth configuration too, to prove validation
    // happens before `client_for` or any HTTP request runs.
    let bad_auth_connection = json!({
        "driver": "bigquery",
        "database": "p",
        "extra": {
            "auth_method": "service_account",
            "credential": "{not valid json",
            "api_endpoint": server.uri()
        }
    });

    for invalid_params in [
        json!({"params": mock_connection(&server)}),
        json!({"params": mock_connection(&server), "session_id": null}),
        json!({"params": mock_connection(&server), "session_id": 123}),
        json!({"params": mock_connection(&server), "session_id": ""}),
        json!({"params": mock_connection(&server), "session_id": "   "}),
        json!({"params": mock_connection(&server), "session_id": " job_1"}),
        json!({"params": mock_connection(&server), "session_id": "job_1 "}),
        json!({"params": mock_connection(&server), "session_id": "US: job_1"}),
        json!({"params": mock_connection(&server), "session_id": " US:job_1"}),
        json!({"params": mock_connection(&server), "session_id": "US:job_1 "}),
        json!({"params": mock_connection(&server), "session_id": "../other/jobs/x"}),
        json!({"params": mock_connection(&server), "session_id": "US:../evil"}),
        json!({"params": mock_connection(&server), "session_id": "job/cancel"}),
        json!({"params": mock_connection(&server), "session_id": "job?location=EU"}),
        json!({"params": mock_connection(&server), "session_id": "US:EU:job_1"}),
        json!({"params": mock_connection(&server), "session_id": ":job_1"}),
        json!({"params": mock_connection(&server), "session_id": "US:"}),
        json!({"params": bad_auth_connection, "session_id": "../bad"}),
    ] {
        let response = call("cancel_server_session", invalid_params.clone()).await;
        assert_eq!(
            response["error"]["code"], -32602,
            "expected -32602 for {invalid_params}, got {response}"
        );
    }

    assert!(
        server.received_requests().await.unwrap().is_empty(),
        "invalid session_id must never trigger HTTP requests"
    );
}

#[tokio::test]
async fn cancel_server_session_handles_locations_and_bare_ids() {
    let server = MockServer::start().await;

    Mock::given(method("POST"))
        .and(path(format!("{JOBS}/job_eu/cancel")))
        .and(query_param("location", "europe-west1"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"job": {}})))
        .expect(1)
        .mount(&server)
        .await;

    Mock::given(method("POST"))
        .and(path(format!("{JOBS}/job_bare/cancel")))
        .and(query_param("location", "US"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"job": {}})))
        .expect(1)
        .mount(&server)
        .await;

    Mock::given(method("POST"))
        .and(path(format!("{JOBS}/job_no_loc/cancel")))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"job": {}})))
        .expect(1)
        .mount(&server)
        .await;

    let conn_with_location = json!({
        "driver": "bigquery",
        "database": "p",
        "extra": {
            "auth_method": "none",
            "api_endpoint": server.uri(),
            "location": "US"
        }
    });

    // Location embedded in session_id overrides the connection's default location.
    let resp = call(
        "cancel_server_session",
        json!({"params": conn_with_location, "session_id": "europe-west1:job_eu"}),
    )
    .await;
    assert_eq!(result(&resp), &Value::Null);

    // Bare job ID falls back to the connection's configured location.
    let resp = call(
        "cancel_server_session",
        json!({"params": conn_with_location, "session_id": "job_bare"}),
    )
    .await;
    assert_eq!(result(&resp), &Value::Null);

    // Bare job ID without a connection location omits the location query param.
    let resp = call(
        "cancel_server_session",
        json!({"params": mock_connection(&server), "session_id": "job_no_loc"}),
    )
    .await;
    assert_eq!(result(&resp), &Value::Null);
    let no_loc_queries = queries(&server, "POST", &format!("{JOBS}/job_no_loc/cancel")).await;
    assert_eq!(no_loc_queries.len(), 1);
    assert_eq!(query_value(&no_loc_queries[0], "location"), None);
}

#[tokio::test]
async fn cancel_server_session_uses_billing_project_when_configured() {
    let server = MockServer::start().await;

    Mock::given(method("POST"))
        .and(path("/bigquery/v2/projects/billing-proj/jobs/job_1/cancel"))
        .and(query_param("location", "EU"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"job": {}})))
        .expect(1)
        .mount(&server)
        .await;

    let conn = json!({
        "driver": "bigquery",
        "database": "bigquery-public-data",
        "extra": {
            "auth_method": "none",
            "api_endpoint": server.uri(),
            "billing_project": "billing-proj"
        }
    });
    let resp = call(
        "cancel_server_session",
        json!({"params": conn, "session_id": "EU:job_1"}),
    )
    .await;
    assert_eq!(result(&resp), &Value::Null);
}

#[tokio::test]
async fn cancel_server_session_returns_clear_errors_on_404_and_403() {
    let server = MockServer::start().await;

    Mock::given(method("POST"))
        .and(path(format!("{JOBS}/missing_job/cancel")))
        .respond_with(ResponseTemplate::new(404).set_body_json(json!({
            "error": {
                "code": 404,
                "message": "Not found: Job p:missing_job",
                "errors": [{"reason": "notFound", "message": "Not found"}]
            }
        })))
        .mount(&server)
        .await;

    Mock::given(method("POST"))
        .and(path(format!("{JOBS}/forbidden_job/cancel")))
        .respond_with(ResponseTemplate::new(403).set_body_json(json!({
            "error": {
                "code": 403,
                "message": "Access Denied: User does not have bigquery.jobs.update permission",
                "errors": [{"reason": "accessDenied", "message": "Access Denied"}]
            }
        })))
        .mount(&server)
        .await;

    let not_found = call(
        "cancel_server_session",
        json!({"params": mock_connection(&server), "session_id": "US:missing_job"}),
    )
    .await;
    assert_eq!(not_found["error"]["code"], -32603);
    let msg = not_found["error"]["message"].as_str().unwrap();
    assert!(msg.contains("not found"), "{msg}");
    assert!(msg.contains("already finished"), "{msg}");

    let forbidden = call(
        "cancel_server_session",
        json!({"params": mock_connection(&server), "session_id": "US:forbidden_job"}),
    )
    .await;
    assert_eq!(forbidden["error"]["code"], -32603);
    let msg = forbidden["error"]["message"].as_str().unwrap();
    assert!(msg.contains("Insufficient BigQuery permissions"), "{msg}");
    assert!(msg.contains("bigquery.jobs.update"), "{msg}");
}

#[tokio::test]
async fn terminate_server_session_validates_id_and_returns_method_not_supported() {
    let server = MockServer::start().await;

    let invalid = call(
        "terminate_server_session",
        json!({"params": mock_connection(&server), "session_id": " bad_id "}),
    )
    .await;
    assert_eq!(invalid["error"]["code"], -32602);

    let missing = call(
        "terminate_server_session",
        json!({"params": mock_connection(&server)}),
    )
    .await;
    assert_eq!(missing["error"]["code"], -32602);

    let unsupported = call(
        "terminate_server_session",
        json!({"params": mock_connection(&server), "session_id": "US:job_1"}),
    )
    .await;
    assert_eq!(unsupported["error"]["code"], -32601);
    let message = unsupported["error"]["message"].as_str().unwrap();
    assert!(message.contains("cancel_server_session"), "{message}");

    assert!(
        server.received_requests().await.unwrap().is_empty(),
        "terminate_server_session must not make HTTP requests"
    );
}

#[tokio::test]
async fn list_server_sessions_marks_is_current_while_initial_jobs_query_post_is_in_flight() {
    use std::sync::{Arc, Mutex};
    use tokio::sync::Notify;
    use wiremock::Respond;

    let server = MockServer::start().await;
    let post_received = Arc::new(Notify::new());
    let captured_run_label: Arc<Mutex<Option<String>>> = Arc::new(Mutex::new(None));

    struct DelayedQueryRespond {
        post_received: Arc<Notify>,
        captured_run_label: Arc<Mutex<Option<String>>>,
    }

    impl Respond for DelayedQueryRespond {
        fn respond(&self, request: &wiremock::Request) -> ResponseTemplate {
            let body: Value = serde_json::from_slice(&request.body).unwrap();
            let run_label = body
                .pointer("/labels/tabularis_run")
                .and_then(Value::as_str)
                .map(str::to_owned);
            *self.captured_run_label.lock().unwrap() = run_label;
            self.post_received.notify_one();
            ResponseTemplate::new(200)
                .set_delay(std::time::Duration::from_millis(400))
                .set_body_json(json!({
                    "jobReference": {"projectId": "p", "jobId": "job_inflight", "location": "US"},
                    "jobComplete": true,
                    "schema": {"fields": [{"name": "n", "type": "INT64"}]},
                    "rows": [{"f": [{"v": "1"}]}],
                    "totalRows": "1"
                }))
        }
    }

    Mock::given(method("POST"))
        .and(path("/bigquery/v2/projects/p/queries"))
        .respond_with(DelayedQueryRespond {
            post_received: post_received.clone(),
            captured_run_label: captured_run_label.clone(),
        })
        .mount(&server)
        .await;

    let captured_for_list = captured_run_label.clone();
    struct ListWithCapturedLabel(Arc<Mutex<Option<String>>>);
    impl Respond for ListWithCapturedLabel {
        fn respond(&self, _request: &wiremock::Request) -> ResponseTemplate {
            let run_label = self
                .0
                .lock()
                .unwrap()
                .clone()
                .expect("tabularis_run label must be sent in POST /queries");
            ResponseTemplate::new(200).set_body_json(json!({
                "jobs": [{
                    "jobReference": {"projectId": "p", "jobId": "job_inflight", "location": "US"},
                    "user_email": "alice@example.com",
                    "status": {"state": "RUNNING"},
                    "statistics": {"startTime": "1700000000000"},
                    "configuration": {
                        "labels": {
                            "client": "tabularis",
                            "tabularis_run": run_label
                        },
                        "query": {"query": "SELECT 1"}
                    }
                }]
            }))
        }
    }

    Mock::given(method("GET"))
        .and(path(JOBS))
        .respond_with(ListWithCapturedLabel(captured_for_list))
        .mount(&server)
        .await;

    let conn = mock_connection(&server);
    let query_task = tokio::spawn(call(
        "execute_query",
        json!({"params": conn, "query": "SELECT 1"}),
    ));

    post_received.notified().await;

    let list_resp = call(
        "list_server_sessions",
        json!({"params": mock_connection(&server)}),
    )
    .await;
    let sessions = result(&list_resp).as_array().unwrap();
    assert_eq!(sessions.len(), 1);
    assert_eq!(sessions[0]["id"], "US:job_inflight");
    assert_eq!(
        sessions[0]["is_current"], true,
        "query must be marked is_current while initial POST /queries is still in flight"
    );

    let query_resp = query_task.await.unwrap();
    assert!(query_resp.get("error").is_none(), "{query_resp}");
}

#[tokio::test]
async fn list_server_sessions_does_not_misclassify_quota_403_as_permission_denied() {
    let server = MockServer::start().await;

    Mock::given(method("GET"))
        .and(path(JOBS))
        .and(query_param("allUsers", "true"))
        .respond_with(ResponseTemplate::new(403).set_body_json(json!({
            "error": {
                "code": 403,
                "message": "Quota exceeded: Your project exceeded quota for jobs.list",
                "errors": [{"reason": "quotaExceeded", "message": "Quota exceeded"}]
            }
        })))
        .expect(1)
        .mount(&server)
        .await;

    let resp = call(
        "list_server_sessions",
        json!({"params": mock_connection(&server)}),
    )
    .await;
    assert_eq!(resp["error"]["code"], -32603);
    let msg = resp["error"]["message"].as_str().unwrap();
    assert!(msg.contains("Quota exceeded"), "{msg}");
    assert!(!msg.contains("Insufficient BigQuery permissions"), "{msg}");
}

#[tokio::test]
async fn list_server_sessions_rejects_duplicate_page_token() {
    let server = MockServer::start().await;

    Mock::given(method("GET"))
        .and(path(JOBS))
        .and(query_param("allUsers", "true"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "jobs": [],
            "nextPageToken": "loop_tok"
        })))
        .mount(&server)
        .await;

    let resp = call(
        "list_server_sessions",
        json!({"params": mock_connection(&server)}),
    )
    .await;
    assert_eq!(resp["error"]["code"], -32603);
    let msg = resp["error"]["message"].as_str().unwrap();
    assert!(msg.contains("loop_tok"), "{msg}");
}
