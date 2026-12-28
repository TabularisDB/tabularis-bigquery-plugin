//! JSON-RPC handlers for Server Sessions (`list_server_sessions`,
//! `cancel_server_session`, `terminate_server_session`).

use serde_json::{json, Value};

use crate::client;
use crate::models::{inner_params, ConnectionParams};
use crate::rpc::{error_response, ok_response};
use crate::server_sessions::{self, SessionTarget};

fn parse_session_id_param(params: &Value) -> Result<SessionTarget, String> {
    let raw = params
        .get("session_id")
        .and_then(Value::as_str)
        .ok_or_else(|| "Invalid params: 'session_id' must be a non-empty string".to_string())?;
    server_sessions::parse_session_id(raw)
}

pub async fn list_server_sessions(id: Value, params: &Value) -> Value {
    let connection = ConnectionParams::from_value(inner_params(params));
    let client = match client::client_for(&connection).await {
        Ok(client) => client,
        Err(error) => return error_response(id, -32603, &error),
    };
    match client.list_server_sessions().await {
        Ok(sessions) => ok_response(id, json!(sessions)),
        Err(error) => error_response(id, -32603, &error),
    }
}

pub async fn cancel_server_session(id: Value, params: &Value) -> Value {
    let target = match parse_session_id_param(params) {
        Ok(target) => target,
        Err(error) => return error_response(id, -32602, &error),
    };
    let connection = ConnectionParams::from_value(inner_params(params));
    let client = match client::client_for(&connection).await {
        Ok(client) => client,
        Err(error) => return error_response(id, -32603, &error),
    };
    match client.cancel_server_session(&target).await {
        Ok(()) => ok_response(id, Value::Null),
        Err(error) => error_response(id, -32603, &error),
    }
}

pub async fn terminate_server_session(id: Value, params: &Value) -> Value {
    if let Err(error) = parse_session_id_param(params) {
        return error_response(id, -32602, &error);
    }
    error_response(
        id,
        -32601,
        "BigQuery is a serverless query engine and does not support terminating server sessions; use cancel_server_session to cancel a running query job instead.",
    )
}
