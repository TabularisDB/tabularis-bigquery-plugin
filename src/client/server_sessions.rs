//! BigQuery Jobs API calls backing Server Sessions (`jobs.list` and
//! `jobs.cancel`).

use std::collections::HashSet;

use serde_json::Value;

use super::transport::CallError;
use super::{BigQueryClient, JobRef};
use crate::server_sessions::{self, ServerSession, SessionTarget};

/// Upper bound on `jobs.list` pages read while listing running/pending jobs.
const MAX_SESSION_JOB_PAGES: usize = 20;

impl BigQueryClient {
    /// List currently running and pending query jobs in the billing project.
    ///
    /// First requests `allUsers=true` (requires `bigquery.jobs.listAll`). If
    /// BigQuery returns HTTP 403 permission denied, falls back to
    /// `allUsers=false` (requires `bigquery.jobs.list`) so users without
    /// project-wide job listing permission can still monitor their own jobs.
    pub async fn list_server_sessions(&self) -> Result<Vec<ServerSession>, String> {
        let jobs = match self.list_active_jobs(true).await {
            Ok(jobs) => jobs,
            Err(error) if is_permission_denied(&error) => {
                match self.list_active_jobs(false).await {
                    Ok(jobs) => jobs,
                    Err(fallback_error) if is_permission_denied(&fallback_error) => {
                        return Err(format!(
                            "Insufficient BigQuery permissions to list jobs in project '{}'. Grant bigquery.jobs.listAll (to view all users' jobs) or bigquery.jobs.list / bigquery.jobs.create (to view your own jobs). Details: {}",
                            self.project_id,
                            api_message(&fallback_error)
                        ));
                    }
                    Err(fallback_error) => return Err(fallback_error.describe()),
                }
            }
            Err(error) => return Err(error.describe()),
        };

        let now_ms = u64::try_from(chrono::Utc::now().timestamp_millis()).unwrap_or_default();
        Ok(server_sessions::map_jobs_to_sessions(
            &jobs,
            &self.project_id,
            now_ms,
            server_sessions::is_active_session,
        ))
    }

    async fn list_active_jobs(&self, all_users: bool) -> Result<Vec<Value>, CallError> {
        let mut jobs = Vec::new();
        let mut page_token: Option<String> = None;
        let mut seen_tokens: HashSet<String> = HashSet::new();

        for _ in 0..MAX_SESSION_JOB_PAGES {
            let mut query = vec![
                (
                    "allUsers".to_string(),
                    if all_users { "true" } else { "false" }.to_string(),
                ),
                ("projection".to_string(), "full".to_string()),
                ("stateFilter".to_string(), "running".to_string()),
                ("stateFilter".to_string(), "pending".to_string()),
                ("maxResults".to_string(), "1000".to_string()),
            ];
            if let Some(token) = &page_token {
                query.push(("pageToken".to_string(), token.clone()));
            }
            let response = self
                .get(&["projects", &self.project_id, "jobs"], &query)
                .await?;
            jobs.extend(
                response
                    .get("jobs")
                    .and_then(Value::as_array)
                    .cloned()
                    .unwrap_or_default(),
            );
            page_token = response
                .get("nextPageToken")
                .and_then(Value::as_str)
                .filter(|token| !token.is_empty())
                .map(str::to_owned);
            match &page_token {
                None => return Ok(jobs),
                Some(token) if !seen_tokens.insert(token.clone()) => {
                    return Err(CallError::Other(format!(
                        "BigQuery returned the page token '{token}' twice while listing active jobs in project '{}'",
                        self.project_id
                    )));
                }
                Some(_) => {}
            }
        }
        Ok(jobs)
    }

    /// Cancel a running or pending BigQuery job via `jobs.cancel`.
    pub async fn cancel_server_session(&self, target: &SessionTarget) -> Result<(), String> {
        let job = JobRef {
            project: self.project_id.clone(),
            job_id: target.job_id.clone(),
            location: target.location.clone().or_else(|| self.location.clone()),
        };
        match self.cancel_job_raw(&job).await {
            Ok(()) => Ok(()),
            Err(CallError::Api(api)) if api.status == Some(404) => Err(format!(
                "BigQuery job '{}' was not found in project '{}' (it may have already finished, or verify the job location). Details: {}",
                job.job_id,
                job.project,
                api.message
            )),
            Err(CallError::Api(api)) if is_permission_denied_api(&api) => Err(format!(
                "Insufficient BigQuery permissions to cancel job '{}' in project '{}'. Grant bigquery.jobs.create (to cancel your own jobs) or bigquery.jobs.update (to cancel any user's jobs) on the billing project. Details: {}",
                job.job_id,
                job.project,
                api.message
            )),
            Err(error) => Err(error.describe()),
        }
    }
}

fn is_permission_denied(error: &CallError) -> bool {
    match error {
        CallError::Api(api) => is_permission_denied_api(api),
        CallError::Other(_) => false,
    }
}

fn is_permission_denied_api(api: &crate::errors::ApiError) -> bool {
    api.status == Some(403)
        && matches!(
            api.reason(),
            "accessDenied" | "PERMISSION_DENIED" | "forbidden"
        )
}

fn api_message(error: &CallError) -> String {
    match error {
        CallError::Api(api) => api.message.clone(),
        CallError::Other(message) => message.clone(),
    }
}
