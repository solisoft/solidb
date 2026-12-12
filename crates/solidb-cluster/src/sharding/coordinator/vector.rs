use super::{get_http_client, remote_failure, DbError, ShardCoordinator};
use serde_json::{json, Map, Value};

impl ShardCoordinator {
    /// Each primary contributes its best k. A missing shard is an error,
    /// since its candidates could outrank every result seen so far.
    #[allow(clippy::too_many_arguments)]
    pub async fn search_vectors(
        &self,
        db: &str,
        name: &str,
        index: &str,
        query: &[f32],
        k: usize,
        overfetch: usize,
        ef: Option<usize>,
        filter: &Map<String, Value>,
    ) -> Result<Vec<(Value, f32)>, DbError> {
        let table = self
            .get_shard_table(db, name)
            .ok_or_else(|| DbError::Unavailable("Missing vector shard table".into()))?;
        if table.frozen || table.num_shards == 0 {
            return Err(DbError::Unavailable(
                "Vector shard placement changing".into(),
            ));
        }
        let database = self.storage.get_database(db)?;
        let ranking = database.get_collection(name)?.get_vector_index(index)?;
        let local = self.my_node_id();
        let mut best = Vec::new();
        for n in 0..table.num_shards {
            let node = &table
                .assignments
                .get(&n)
                .ok_or_else(|| DbError::Unavailable(format!("Missing primary for {name}_s{n}")))?
                .primary_node;
            let physical = format!("{name}_s{n}");
            if node == &local || node == "local" {
                best.extend(
                    database
                        .get_collection(&physical)?
                        .vector_search_filtered(index, query, k, overfetch, ef, filter)?,
                );
            } else {
                let addr = self.get_node_api_address(node).ok_or_else(|| {
                    DbError::Unavailable(format!("Missing vector primary {node}"))
                })?;
                let mut url = reqwest::Url::parse(&crate::cluster::http::peer_url(&addr, "/"))
                    .map_err(|e| DbError::InternalError(e.to_string()))?;
                url.path_segments_mut()
                    .map_err(|_| DbError::InternalError("Invalid peer URL".into()))?
                    .extend(["_api", "database", db, "vector", &physical, index, "search"]);
                let body = json!({
                    "vector": query, "limit": k, "ef_search": ef,
                    "overfetch": overfetch, "filter": filter
                });
                let response = get_http_client()
                    .post(url)
                    .header("X-Shard-Direct", "true")
                    .header("X-Cluster-Secret", self.cluster_secret())
                    .json(&body)
                    .timeout(std::time::Duration::from_secs(8))
                    .send()
                    .await
                    .map_err(|e| DbError::Unavailable(e.to_string()))?;
                if !response.status().is_success() {
                    return Err(remote_failure("vector search", response).await);
                }
                #[derive(serde::Deserialize)]
                struct Candidate {
                    document: Value,
                    score: f32,
                }
                #[derive(serde::Deserialize)]
                struct Page {
                    results: Vec<Candidate>,
                    count: usize,
                }
                let page: Page = response
                    .json()
                    .await
                    .map_err(|e| DbError::Unavailable(e.to_string()))?;
                if page.count != page.results.len()
                    || page.results.iter().any(|r| !r.document["_key"].is_string())
                {
                    return Err(DbError::Unavailable("Incomplete vector response".into()));
                }
                best.extend(page.results.into_iter().map(|r| (r.document, r.score)));
            }
            best.sort_by(|a, b| {
                ranking
                    .better(a.1, b.1)
                    .then_with(|| a.0["_key"].as_str().cmp(&b.0["_key"].as_str()))
            });
            best.truncate(k);
        }
        Ok(best)
    }
}
