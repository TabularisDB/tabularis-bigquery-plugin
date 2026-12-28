//! Server Sessions domain logic: BigQuery job mapping, strict session ID
//! validation, and tracking of query jobs launched by this plugin process.

use std::collections::HashMap;
use std::sync::{Mutex, OnceLock};

use serde::{Deserialize, Serialize};
use serde_json::Value;

const MAX_JOB_ID_LEN: usize = 1_024;
const MAX_LOCATION_LEN: usize = 64;

/// A BigQuery running or pending query job presented in Tabularis's Server
/// Sessions view.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ServerSession {
    pub id: String,
    pub user: String,
    pub host: Option<String>,
    pub database: Option<String>,
    pub command: Option<String>,
    pub state: Option<String>,
    pub duration_ms: Option<u64>,
    pub query: Option<String>,
    pub is_current: bool,
}

/// Parsed target of a `cancel_server_session` or `terminate_server_session`
/// request (`<location>:<jobId>` or `<jobId>`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionTarget {
    pub location: Option<String>,
    pub job_id: String,
}

/// Format a BigQuery job reference as a self-contained session ID so
/// cancellation preserves non-default job locations across calls.
pub fn format_session_id(location: Option<&str>, job_id: &str) -> String {
    match location.filter(|value| !value.is_empty()) {
        Some(location) => format!("{location}:{job_id}"),
        None => job_id.to_string(),
    }
}

/// Strictly validate and parse a `session_id` (`<jobId>` or
/// `<location>:<jobId>`). Rejects empty values, leading/trailing/internal
/// whitespace, path-traversal sequences, URL delimiters, and invalid BigQuery
/// job or location characters before any auth or HTTP call is attempted.
pub fn parse_session_id(raw: &str) -> Result<SessionTarget, String> {
    if raw.is_empty() {
        return Err("Invalid params: 'session_id' must not be empty".to_string());
    }
    if let Some((location, job_id)) = raw.split_once(':') {
        if !is_valid_location(location) {
            return Err(format!(
                "Invalid params: invalid BigQuery job location in session_id '{raw}'"
            ));
        }
        if !is_valid_job_id(job_id) {
            return Err(format!(
                "Invalid params: invalid BigQuery job ID in session_id '{raw}'"
            ));
        }
        return Ok(SessionTarget {
            location: Some(location.to_string()),
            job_id: job_id.to_string(),
        });
    }

    if !is_valid_job_id(raw) {
        return Err(format!(
            "Invalid params: invalid BigQuery job ID '{raw}' (expected '<jobId>' or '<location>:<jobId>' using only ASCII letters, digits, '_' and '-')"
        ));
    }
    Ok(SessionTarget {
        location: None,
        job_id: raw.to_string(),
    })
}

fn is_valid_job_id(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= MAX_JOB_ID_LEN
        && value
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'_' || byte == b'-')
}

fn is_valid_location(value: &str) -> bool {
    let bytes = value.as_bytes();
    !bytes.is_empty()
        && bytes.len() <= MAX_LOCATION_LEN
        && bytes[0].is_ascii_alphanumeric()
        && bytes
            .iter()
            .all(|&byte| byte.is_ascii_alphanumeric() || byte == b'_' || byte == b'-')
}

// ---------------------------------------------------------------------------
// Active plugin-launched job and pre-response run-label registries for `is_current`.

/// BigQuery job label key stamped before `jobs.query` is sent so queries remain
/// identifiable as `is_current: true` even while the initial `jobs.query` HTTP
/// call is still waiting on `timeoutMs`.
pub const TABULARIS_RUN_LABEL: &str = "tabularis_run";

static ACTIVE_JOBS: OnceLock<Mutex<HashMap<(String, String), usize>>> = OnceLock::new();
static ACTIVE_RUNS: OnceLock<Mutex<HashMap<(String, String), usize>>> = OnceLock::new();

fn active_jobs() -> &'static Mutex<HashMap<(String, String), usize>> {
    ACTIVE_JOBS.get_or_init(|| Mutex::new(HashMap::new()))
}

fn active_runs() -> &'static Mutex<HashMap<(String, String), usize>> {
    ACTIVE_RUNS.get_or_init(|| Mutex::new(HashMap::new()))
}

/// RAII guard keeping a BigQuery job marked as launched by this plugin until
/// the job finishes, fails, or is cancelled.
pub struct ActiveJobGuard {
    project: String,
    job_id: String,
}

impl Drop for ActiveJobGuard {
    fn drop(&mut self) {
        if let Ok(mut jobs) = active_jobs().lock() {
            let key = (self.project.clone(), self.job_id.clone());
            if let Some(count) = jobs.get_mut(&key) {
                if *count <= 1 {
                    jobs.remove(&key);
                } else {
                    *count -= 1;
                }
            }
        }
    }
}

/// RAII guard keeping a pre-registered `tabularis_run` label marked as active
/// from before `jobs.query` is sent until the query finishes, fails, or is
/// cancelled.
pub struct ActiveRunGuard {
    project: String,
    run_id: String,
}

impl Drop for ActiveRunGuard {
    fn drop(&mut self) {
        if let Ok(mut runs) = active_runs().lock() {
            let key = (self.project.clone(), self.run_id.clone());
            if let Some(count) = runs.get_mut(&key) {
                if *count <= 1 {
                    runs.remove(&key);
                } else {
                    *count -= 1;
                }
            }
        }
    }
}

/// Register a running job launched by this plugin so `list_server_sessions`
/// marks it with `is_current: true`.
pub fn track_active_job(project: &str, job_id: &str) -> ActiveJobGuard {
    let project = project.to_string();
    let job_id = job_id.to_string();
    if let Ok(mut jobs) = active_jobs().lock() {
        *jobs.entry((project.clone(), job_id.clone())).or_insert(0) += 1;
    }
    ActiveJobGuard { project, job_id }
}

/// Register a unique `tabularis_run` label before `jobs.query` is sent so
/// queries still inside their initial `timeoutMs` wait are marked `is_current`.
pub fn track_active_run(project: &str, run_id: &str) -> ActiveRunGuard {
    let project = project.to_string();
    let run_id = run_id.to_string();
    if let Ok(mut runs) = active_runs().lock() {
        *runs.entry((project.clone(), run_id.clone())).or_insert(0) += 1;
    }
    ActiveRunGuard { project, run_id }
}

/// Returns whether `(project, job_id)` is currently tracked as an active job
/// launched by this plugin.
pub fn is_active_job(project: &str, job_id: &str) -> bool {
    active_jobs()
        .lock()
        .ok()
        .is_some_and(|jobs| jobs.contains_key(&(project.to_string(), job_id.to_string())))
}

/// Returns whether `(project, run_id)` is currently tracked as an in-flight
/// query run launched by this plugin.
pub fn is_active_run(project: &str, run_id: &str) -> bool {
    active_runs()
        .lock()
        .ok()
        .is_some_and(|runs| runs.contains_key(&(project.to_string(), run_id.to_string())))
}

/// Returns whether a BigQuery job matches either a tracked job ID or an active
/// `tabularis_run` label in this plugin process.
pub fn is_active_session(project: &str, job_id: &str, run_label: Option<&str>) -> bool {
    is_active_job(project, job_id) || run_label.is_some_and(|run_id| is_active_run(project, run_id))
}

// ---------------------------------------------------------------------------
// BigQuery Jobs API -> ServerSession mapping.

/// Map a list of BigQuery job resources from `jobs.list` into Tabularis
/// `ServerSession` entries, keeping only active/pending query jobs.
pub fn map_jobs_to_sessions<F>(
    jobs: &[Value],
    default_project: &str,
    now_ms: u64,
    is_current: F,
) -> Vec<ServerSession>
where
    F: Fn(&str, &str, Option<&str>) -> bool,
{
    jobs.iter()
        .filter_map(|job| map_job_to_session(job, default_project, now_ms, &is_current))
        .collect()
}

/// Map one BigQuery job resource into a `ServerSession`, or `None` if it is
/// not an active/pending query job or lacks a job ID.
pub fn map_job_to_session<F>(
    job: &Value,
    default_project: &str,
    now_ms: u64,
    is_current: F,
) -> Option<ServerSession>
where
    F: Fn(&str, &str, Option<&str>) -> bool,
{
    let query_config = job.pointer("/configuration/query")?.as_object()?;
    let state = job
        .pointer("/status/state")
        .and_then(Value::as_str)
        .or_else(|| job.get("state").and_then(Value::as_str))
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_owned);
    if state
        .as_deref()
        .is_some_and(|value| value.eq_ignore_ascii_case("DONE"))
    {
        return None;
    }

    let job_id = job
        .pointer("/jobReference/jobId")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())?;
    let project = job
        .pointer("/jobReference/projectId")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .unwrap_or(default_project);
    let location = job
        .pointer("/jobReference/location")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty());

    let user = job
        .get("user_email")
        .and_then(Value::as_str)
        .map(str::trim)
        .unwrap_or_default()
        .to_string();

    let database = format_database(query_config.get("defaultDataset"), project);
    let query = query_config
        .get("query")
        .and_then(Value::as_str)
        .filter(|text| !text.trim().is_empty())
        .map(str::to_owned);

    let started_ms = parse_timestamp_ms(job.pointer("/statistics/startTime"))
        .or_else(|| parse_timestamp_ms(job.pointer("/statistics/creationTime")));
    let duration_ms = started_ms.map(|started| now_ms.saturating_sub(started));
    let run_label = job
        .pointer("/configuration/labels")
        .and_then(|labels| labels.get(TABULARIS_RUN_LABEL))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty());

    Some(ServerSession {
        id: format_session_id(location, job_id),
        user,
        host: location.map(str::to_owned),
        database,
        command: Some("QUERY".to_string()),
        state,
        duration_ms,
        query,
        is_current: is_current(project, job_id, run_label),
    })
}

fn format_database(default_dataset: Option<&Value>, project: &str) -> Option<String> {
    let dataset_id = default_dataset
        .and_then(|value| value.get("datasetId"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty());
    let dataset_project = default_dataset
        .and_then(|value| value.get("projectId"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .unwrap_or(project);

    match dataset_id {
        Some(dataset) if !dataset_project.is_empty() => {
            Some(format!("{dataset_project}.{dataset}"))
        }
        Some(dataset) => Some(dataset.to_string()),
        None if !project.is_empty() => Some(project.to_string()),
        None => None,
    }
}

fn parse_timestamp_ms(value: Option<&Value>) -> Option<u64> {
    value
        .and_then(|value| match value {
            Value::String(text) => text.trim().parse::<u64>().ok(),
            Value::Number(number) => number.as_u64(),
            _ => None,
        })
        .filter(|&ms| ms > 0)
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::{
        format_session_id, is_active_job, map_jobs_to_sessions, parse_session_id, track_active_job,
        SessionTarget,
    };

    #[test]
    fn parses_valid_bare_and_location_qualified_session_ids() {
        assert_eq!(
            parse_session_id("bquxjob_1234-abcd").unwrap(),
            SessionTarget {
                location: None,
                job_id: "bquxjob_1234-abcd".to_string(),
            }
        );
        assert_eq!(
            parse_session_id("US:bquxjob_1234-abcd").unwrap(),
            SessionTarget {
                location: Some("US".to_string()),
                job_id: "bquxjob_1234-abcd".to_string(),
            }
        );
        assert_eq!(
            parse_session_id("europe-west1:job_42").unwrap(),
            SessionTarget {
                location: Some("europe-west1".to_string()),
                job_id: "job_42".to_string(),
            }
        );

        let encoded = format_session_id(Some("asia-northeast1"), "job_99");
        assert_eq!(encoded, "asia-northeast1:job_99");
        assert_eq!(
            parse_session_id(&encoded).unwrap(),
            SessionTarget {
                location: Some("asia-northeast1".to_string()),
                job_id: "job_99".to_string(),
            }
        );
    }

    #[test]
    fn rejects_empty_whitespace_path_traversal_and_malformed_session_ids() {
        let too_long_job = "a".repeat(1_025);
        let too_long_loc = format!("{}:job_1", "a".repeat(65));
        for invalid in [
            "",
            " ",
            "\t",
            " job_1",
            "job_1 ",
            " job_1 ",
            "US: job_1",
            " US:job_1",
            "US:job_1 ",
            "job 1",
            "job\n1",
            "../other",
            "job/../../cancel",
            "US:../evil",
            "US:job/cancel",
            "US:job\\cancel",
            "job?location=EU",
            "job#fragment",
            "job%2Fevil",
            ":job_1",
            "US:",
            "US:EU:job_1",
            "-US:job_1",
            "_US:job_1",
            "US.1:job_1",
            too_long_job.as_str(),
            too_long_loc.as_str(),
        ] {
            assert!(
                parse_session_id(invalid).is_err(),
                "expected invalid session_id to be rejected: {invalid:?}"
            );
        }
    }

    #[test]
    fn maps_query_jobs_filters_non_queries_and_calculates_durations() {
        let now_ms = 1_700_000_050_000_u64;
        let jobs = vec![
            json!({
                "jobReference": {"projectId": "proj", "jobId": "running_1", "location": "europe-west1"},
                "user_email": "alice@example.com",
                "status": {"state": "RUNNING"},
                "statistics": {
                    "creationTime": "1700000000000",
                    "startTime": "1700000010000"
                },
                "configuration": {
                    "jobType": "QUERY",
                    "query": {
                        "query": "SELECT * FROM events",
                        "defaultDataset": {"projectId": "data-proj", "datasetId": "analytics"}
                    }
                }
            }),
            json!({
                "jobReference": {"projectId": "proj", "jobId": "pending_1", "location": "US"},
                "user_email": "bob@example.com",
                "state": "PENDING",
                "statistics": {
                    "creationTime": "1700000045000",
                    "startTime": "0"
                },
                "configuration": {
                    "jobType": "QUERY",
                    "query": {
                        "query": "SELECT 1"
                    }
                }
            }),
            json!({
                "jobReference": {"projectId": "proj", "jobId": "future_clock", "location": "US"},
                "user_email": "carol@example.com",
                "status": {"state": "RUNNING"},
                "statistics": {
                    "startTime": "1700000099000"
                },
                "configuration": {
                    "query": {"query": "SELECT 2"}
                }
            }),
            json!({
                "jobReference": {"projectId": "proj", "jobId": "load_job", "location": "US"},
                "user_email": "etl@example.com",
                "status": {"state": "RUNNING"},
                "configuration": {
                    "jobType": "LOAD",
                    "load": {"sourceUris": ["gs://bucket/file.csv"]}
                }
            }),
            json!({
                "jobReference": {"projectId": "proj", "jobId": "done_job", "location": "US"},
                "user_email": "done@example.com",
                "status": {"state": "DONE"},
                "configuration": {
                    "query": {"query": "SELECT 3"}
                }
            }),
        ];

        let sessions = map_jobs_to_sessions(&jobs, "proj", now_ms, |project, job_id, _run| {
            project == "proj" && job_id == "running_1"
        });
        assert_eq!(sessions.len(), 3);

        assert_eq!(sessions[0].id, "europe-west1:running_1");
        assert_eq!(sessions[0].user, "alice@example.com");
        assert_eq!(sessions[0].host.as_deref(), Some("europe-west1"));
        assert_eq!(sessions[0].database.as_deref(), Some("data-proj.analytics"));
        assert_eq!(sessions[0].command.as_deref(), Some("QUERY"));
        assert_eq!(sessions[0].state.as_deref(), Some("RUNNING"));
        assert_eq!(sessions[0].duration_ms, Some(40_000));
        assert_eq!(sessions[0].query.as_deref(), Some("SELECT * FROM events"));
        assert!(sessions[0].is_current);

        assert_eq!(sessions[1].id, "US:pending_1");
        assert_eq!(sessions[1].user, "bob@example.com");
        assert_eq!(sessions[1].database.as_deref(), Some("proj"));
        assert_eq!(sessions[1].state.as_deref(), Some("PENDING"));
        assert_eq!(sessions[1].duration_ms, Some(5_000));
        assert!(!sessions[1].is_current);

        assert_eq!(sessions[2].id, "US:future_clock");
        assert_eq!(sessions[2].duration_ms, Some(0));
    }

    #[test]
    fn active_job_guard_tracks_and_untracks_with_refcounting() {
        let project = format!("proj-{}", uuid::Uuid::new_v4().simple());
        let job_id = "job_refcount";
        assert!(!is_active_job(&project, job_id));
        {
            let first = track_active_job(&project, job_id);
            assert!(is_active_job(&project, job_id));
            {
                let _second = track_active_job(&project, job_id);
                assert!(is_active_job(&project, job_id));
            }
            assert!(is_active_job(&project, job_id));
            drop(first);
        }
        assert!(!is_active_job(&project, job_id));
    }
}
