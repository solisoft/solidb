//! A driver transaction on a node that is not the writer (card #1074).
//!
//! Every transaction of a cluster runs on the writer node
//! (`ClusterManager::writer_node`, `server::tx_forward`). A driver
//! connection to another node opens its transaction there, through the
//! writer's HTTP transaction routes, as the session's principal
//! (`auth::ON_BEHALF_OF_HEADER`), and sends each staged command, the commit
//! and the rollback the same way. The commit is answered once this node has
//! applied the writer's log up to it.

use serde_json::{json, Value};

use crate::driver::handlers::DriverHandler;
use crate::driver::protocol::{Command, DriverError, IsolationLevel, Response};
use crate::server::auth::{encode_on_behalf_of, Claims, ON_BEHALF_OF_HEADER};

/// A transaction of this connection that lives on the writer node.
#[derive(Debug, Clone)]
pub struct RemoteTx {
    writer: String,
    database: String,
}

/// The writer node and how to reach it, when it is another node than this
/// one and this one can vouch for its callers (a keyfile).
pub(crate) struct Writer {
    node: String,
    address: String,
    secret: String,
    manager: std::sync::Arc<crate::cluster::manager::ClusterManager>,
}

/// The writer node when it is another one, `None` to run here; an error
/// while no writer is elected (cards #1079, #1081).
pub(crate) fn writer_elsewhere(handler: &DriverHandler) -> Result<Option<Writer>, DriverError> {
    let Some(manager) = handler
        .shard_coordinator
        .as_ref()
        .and_then(|c| c.cluster_manager())
        .cloned()
    else {
        return Ok(None);
    };
    let node = match manager.writer() {
        crate::cluster::election::Writer::Alone => return Ok(None),
        crate::cluster::election::Writer::Unknown => {
            return Err(DriverError::TransactionError(
                crate::server::writer_election::no_writer().to_string(),
            ))
        }
        crate::cluster::election::Writer::Node(node) => node,
    };
    if node == manager.local_node_id() {
        return Ok(None);
    }
    let secret = handler
        .storage
        .cluster_config()
        .and_then(|c| c.keyfile.clone())
        .unwrap_or_default();
    if secret.is_empty() {
        return Ok(None);
    }
    let Some(address) = manager.get_node_api_address(&node) else {
        return Err(DriverError::TransactionError(format!(
            "the writer node {node} has no known address; try again"
        )));
    };
    Ok(Some(Writer {
        node,
        address,
        secret,
        manager,
    }))
}

/// After a commit here: wait until a majority of the cluster holds it
/// (card #1086).
pub(crate) async fn await_majority(
    handler: &DriverHandler,
    term: Option<u64>,
) -> Result<(), DriverError> {
    let manager = handler
        .shard_coordinator
        .as_ref()
        .and_then(|c| c.cluster_manager())
        .cloned();
    let Some(log) = manager.as_ref().and_then(|m| m.replication_log()) else {
        return Ok(());
    };
    let secret = handler
        .storage
        .cluster_config()
        .and_then(|c| c.keyfile.clone())
        .unwrap_or_default();
    crate::server::writer_election::await_majority(
        manager.as_ref(),
        log.current_sequence(),
        &secret,
        term,
    )
    .await
    .map_err(|e| DriverError::TransactionError(e.to_string()))
}

/// Whether a transaction held here may commit: this node is alone, or the
/// writer with its lease (card #1081). The term it may commit under.
pub(crate) fn may_commit_here(handler: &DriverHandler) -> Result<Option<u64>, DriverError> {
    let manager = handler
        .shard_coordinator
        .as_ref()
        .and_then(|c| c.cluster_manager())
        .cloned();
    crate::server::writer_election::writer_term(manager.as_ref())
        .map_err(|e| DriverError::TransactionError(e.to_string()))
}

fn writer_of(handler: &DriverHandler, remote: &RemoteTx) -> Result<Writer, DriverError> {
    let manager = handler
        .shard_coordinator
        .as_ref()
        .and_then(|c| c.cluster_manager())
        .cloned()
        .ok_or_else(|| DriverError::TransactionError("no cluster".to_string()))?;
    let address = manager
        .get_node_api_address(&remote.writer)
        .ok_or_else(|| {
            DriverError::TransactionError(format!(
                "the writer node {} that holds this transaction is gone",
                remote.writer
            ))
        })?;
    let secret = handler
        .storage
        .cluster_config()
        .and_then(|c| c.keyfile.clone())
        .unwrap_or_default();
    Ok(Writer {
        node: remote.writer.clone(),
        address,
        secret,
        manager,
    })
}

fn claims(handler: &DriverHandler) -> Claims {
    Claims {
        sub: handler.session_subject.clone(),
        exp: usize::MAX,
        livequery: None,
        roles: Some(handler.session_roles.clone()),
        scoped_databases: handler.session_scoped_databases.clone(),
    }
}

/// Call the writer: `segments` after `/_api/database/{database}/`, each
/// escaped. The answer's body, or the error it gave; and the log sequence
/// a commit answers with.
async fn call(
    handler: &DriverHandler,
    writer: &Writer,
    method: reqwest::Method,
    database: &str,
    segments: &[&str],
    body: Option<Value>,
) -> Result<(Value, Option<u64>), DriverError> {
    let committing = matches!(segments, ["transaction", _, "commit"]);
    let unreachable = |why: String| {
        if committing {
            return DriverError::TransactionError(format!(
                "COMMIT_UNKNOWN: writer {}: {why}",
                writer.node
            ));
        }
        DriverError::TransactionError(format!(
            "transactions run on the writer node {}, which cannot be reached: {why}",
            writer.node
        ))
    };
    let mut url = reqwest::Url::parse(&crate::cluster::http::peer_url(&writer.address, "/"))
        .map_err(|e| unreachable(e.to_string()))?;
    url.path_segments_mut()
        .map_err(|_| unreachable("bad address".to_string()))?
        .clear()
        .extend(["_api", "database", database])
        .extend(segments);
    let mut request = crate::storage::http_client::get_http_client()
        .request(method, url)
        .header("X-Cluster-Secret", &writer.secret)
        .header(ON_BEHALF_OF_HEADER, encode_on_behalf_of(&claims(handler)))
        .timeout(crate::cluster::http::request_timeout());
    if let Some(body) = body {
        request = request.json(&body);
    }
    let answer = request
        .send()
        .await
        .map_err(|e| unreachable(e.to_string()))?;
    let status = answer.status();
    let sequence = answer
        .headers()
        .get(crate::server::tx_forward::LOG_SEQUENCE_HEADER)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.parse::<u64>().ok());
    let text = answer.text().await.unwrap_or_default();
    let value: Value = serde_json::from_str(&text).unwrap_or(Value::Null);
    if status.is_success() {
        if committing && value["status"] != "committed" {
            return Err(DriverError::TransactionError(
                "COMMIT_UNKNOWN: incomplete writer response".into(),
            ));
        }
        return Ok((value, sequence));
    }
    let message = value
        .get("error")
        .and_then(Value::as_str)
        .map(str::to_string)
        .unwrap_or(text);
    if committing {
        let tag = if value["commitOutcome"] == "rejected" {
            "COMMIT_REJECTED"
        } else {
            "COMMIT_UNKNOWN"
        };
        return Err(DriverError::TransactionError(format!("{tag}: {message}")));
    }
    Err(match status.as_u16() {
        401 | 403 => DriverError::AuthError(message),
        _ => DriverError::TransactionError(message),
    })
}

fn isolation_name(level: IsolationLevel) -> &'static str {
    match crate::transaction::IsolationLevel::from(level) {
        crate::transaction::IsolationLevel::ReadUncommitted => "read_uncommitted",
        crate::transaction::IsolationLevel::ReadCommitted => "read_committed",
        crate::transaction::IsolationLevel::RepeatableRead => "repeatable_read",
        crate::transaction::IsolationLevel::Serializable => "serializable",
    }
}

pub(crate) async fn begin(
    handler: &mut DriverHandler,
    writer: Writer,
    database: String,
    isolation_level: IsolationLevel,
) -> Response {
    let body = json!({ "isolationLevel": isolation_name(isolation_level) });
    match call(
        handler,
        &writer,
        reqwest::Method::POST,
        &database,
        &["transaction", "begin"],
        Some(body),
    )
    .await
    {
        Ok((value, _)) => match value.get("id").and_then(Value::as_str) {
            Some(id) => {
                handler.remote_transactions.insert(
                    id.to_string(),
                    RemoteTx {
                        writer: writer.node,
                        database,
                    },
                );
                Response::ok_tx(id.to_string())
            }
            None => Response::error(DriverError::TransactionError(
                "the writer node answered no transaction id".to_string(),
            )),
        },
        Err(e) => Response::error(e),
    }
}

pub(crate) async fn command(
    handler: &mut DriverHandler,
    remote: RemoteTx,
    tx_id: String,
    command: Command,
) -> Response {
    let writer = match writer_of(handler, &remote) {
        Ok(writer) => writer,
        Err(e) => return Response::error(e),
    };
    let tx = tx_id.as_str();
    let (method, segments, body): (reqwest::Method, Vec<String>, Option<Value>) = match command {
        Command::Insert {
            collection,
            key,
            mut document,
            ..
        } => {
            if let (Some(k), Some(obj)) = (key, document.as_object_mut()) {
                obj.insert("_key".to_string(), json!(k));
            }
            (
                reqwest::Method::POST,
                vec![
                    "transaction".into(),
                    tx.into(),
                    "document".into(),
                    collection,
                ],
                Some(document),
            )
        }
        Command::Update {
            collection,
            key,
            document,
            ..
        } => (
            reqwest::Method::PUT,
            vec![
                "transaction".into(),
                tx.into(),
                "document".into(),
                collection,
                key,
            ],
            Some(document),
        ),
        Command::Delete {
            collection, key, ..
        } => (
            reqwest::Method::DELETE,
            vec![
                "transaction".into(),
                tx.into(),
                "document".into(),
                collection,
                key,
            ],
            None,
        ),
        Command::Query {
            sdbql, bind_vars, ..
        } => (
            reqwest::Method::POST,
            vec!["transaction".into(), tx.into(), "query".into()],
            Some(json!({ "query": sdbql, "bindVars": bind_vars.unwrap_or_default() })),
        ),
        _ => {
            return Response::error(DriverError::TransactionError(
                "only Insert, Update, Delete and Query can run inside a transaction".to_string(),
            ))
        }
    };
    let segments: Vec<&str> = segments.iter().map(String::as_str).collect();
    match call(
        handler,
        &writer,
        method.clone(),
        &remote.database,
        &segments,
        body,
    )
    .await
    {
        // A query answers its rows, as `stage_query` does.
        Ok((value, _)) if segments.last() == Some(&"query") => Response::ok(
            value
                .get("result")
                .cloned()
                .unwrap_or(Value::Array(Vec::new())),
        ),
        Ok((_, _)) if method == reqwest::Method::DELETE => Response::ok_empty(),
        Ok((value, _)) => Response::ok(value),
        Err(e) => Response::error(e),
    }
}

pub(crate) async fn commit(
    handler: &mut DriverHandler,
    remote: RemoteTx,
    tx_id: String,
) -> Response {
    let writer = match writer_of(handler, &remote) {
        Ok(writer) => writer,
        Err(e) => {
            return Response::error(DriverError::TransactionError(format!(
                "COMMIT_REJECTED: {e}"
            )))
        }
    };
    match call(
        handler,
        &writer,
        reqwest::Method::POST,
        &remote.database,
        &["transaction", &tx_id, "commit"],
        None,
    )
    .await
    {
        Ok((_, sequence)) => {
            // Read your writes on this node.
            if let Some(sequence) = sequence {
                let _ = writer
                    .manager
                    .await_applied(&writer.node, sequence, std::time::Duration::from_secs(5))
                    .await;
            }
            Response::ok_empty()
        }
        Err(e) => Response::error(e),
    }
}

pub(crate) async fn rollback(
    handler: &mut DriverHandler,
    remote: RemoteTx,
    tx_id: String,
) -> Response {
    let writer = match writer_of(handler, &remote) {
        Ok(writer) => writer,
        Err(e) => return Response::error(e),
    };
    match call(
        handler,
        &writer,
        reqwest::Method::POST,
        &remote.database,
        &["transaction", &tx_id, "rollback"],
        None,
    )
    .await
    {
        Ok(_) => Response::ok_empty(),
        Err(e) => Response::error(e),
    }
}
