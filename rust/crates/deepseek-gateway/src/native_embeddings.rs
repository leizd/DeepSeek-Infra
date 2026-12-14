//! Local embedding calls from the gateway's blocking retrieval tasks.

use std::io::Read;
use std::sync::OnceLock;
use std::time::Duration;

use reqwest::{Url, blocking::Client, header};
use serde::{Deserialize, de::DeserializeOwned};
use serde_json::{Value, json};

use crate::native_llama::loopback_origin;
use crate::scheduler_routes::env_int_clamped;

pub(crate) const PROVIDER_NAME: &str = "llama_server";
const MAX_RESPONSE_BYTES: u64 = 2 * 1024 * 1024;
pub(crate) const MAX_BATCH: usize = 16;
pub(crate) const MAX_RERANK_CANDIDATES: usize = 32;
const MAX_TEXT_BYTES: usize = 32 * 1024;

static CLIENT: OnceLock<Result<Client, reqwest::Error>> = OnceLock::new();

pub(crate) fn selected() -> bool {
    std::env::var("LOCAL_RAG_EMBEDDING_PROVIDER")
        .is_ok_and(|provider| provider.trim().eq_ignore_ascii_case(PROVIDER_NAME))
}

pub(crate) struct NativeEmbeddings {
    endpoint: Url,
    token: Option<String>,
    model: String,
    revision: String,
    dimensions: usize,
}

#[derive(Deserialize)]
struct EmbeddingBatch {
    model: String,
    data: Vec<EmbeddingRow>,
}

#[derive(Deserialize)]
struct EmbeddingRow {
    index: usize,
    embedding: Vec<f64>,
}

pub(crate) struct NativeReranker {
    endpoint: Url,
    token: Option<String>,
    model: String,
}

// A single-slot CPU server can evaluate each item sequentially. Budget for
// the batch, keeping short interactive calls fast and explicit limits absolute.
fn batch_timeout(variable: &str, count: usize, minimum: i64) -> Duration {
    let default = (5 * count.min(6) as i64).max(minimum);
    Duration::from_secs(env_int_clamped(variable, default, 1, 120) as u64)
}

#[derive(Deserialize)]
struct RerankResponse {
    model: String,
    results: Vec<RerankScore>,
}

#[derive(Deserialize)]
pub(crate) struct RerankScore {
    pub index: usize,
    pub relevance_score: f64,
}

fn valid_model_alias(model: &str) -> bool {
    !model.is_empty()
        && model.len() <= 128
        && model
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || b"/._-".contains(&byte))
}

impl NativeEmbeddings {
    pub(crate) fn from_env(dimensions: usize) -> Result<Self, &'static str> {
        let raw_url = std::env::var("LOCAL_RAG_LLAMA_BASE_URL").unwrap_or_default();
        let mut endpoint = loopback_origin(raw_url.trim())
            .ok_or("LOCAL_RAG_LLAMA_BASE_URL must be an HTTP loopback origin")?;
        endpoint.set_path("/v1/embeddings");
        let model = std::env::var("LOCAL_RAG_EMBEDDING_MODEL")
            .unwrap_or_default()
            .trim()
            .to_string();
        if !valid_model_alias(&model) {
            return Err("Set LOCAL_RAG_EMBEDDING_MODEL to the local model alias");
        }
        let revision = std::env::var("LOCAL_RAG_EMBEDDING_MODEL_SHA256")
            .unwrap_or_default()
            .trim()
            .to_ascii_lowercase();
        if revision.len() != 64 || !revision.bytes().all(|byte| byte.is_ascii_hexdigit()) {
            return Err("Set LOCAL_RAG_EMBEDDING_MODEL_SHA256 to the local model file digest");
        }
        let token = std::env::var("LOCAL_RAG_LLAMA_TOKEN")
            .ok()
            .filter(|token| !token.is_empty());
        Ok(Self {
            endpoint,
            token,
            model,
            revision,
            dimensions,
        })
    }

    pub(crate) fn space(&self) -> String {
        format!(
            "{PROVIDER_NAME}:{}:{}:{}",
            self.model, self.revision, self.dimensions
        )
    }

    pub(crate) fn model(&self) -> &str {
        &self.model
    }

    pub(crate) fn dimensions(&self) -> usize {
        self.dimensions
    }

    pub(crate) fn embed(&self, texts: &[&str]) -> Result<Vec<Vec<f64>>, &'static str> {
        if texts.is_empty()
            || texts.len() > MAX_BATCH
            || texts
                .iter()
                .any(|text| text.trim().is_empty() || text.len() > MAX_TEXT_BYTES)
        {
            return Err("The local embedding input exceeds the configured limits");
        }
        let batch = local_model_json(
            &self.endpoint,
            self.token.as_deref(),
            batch_timeout("LOCAL_RAG_LLAMA_TIMEOUT_SECONDS", texts.len(), 5),
            json!({"model": self.model, "input": texts, "encoding_format": "float"}),
        )?;
        unpack_vectors(batch, &self.model, self.dimensions, texts.len())
    }
}

impl NativeReranker {
    pub(crate) fn from_env() -> Result<Option<Self>, &'static str> {
        let raw_url = std::env::var("LOCAL_RAG_RERANKER_BASE_URL").unwrap_or_default();
        let raw_model = std::env::var("LOCAL_RAG_RERANKER_MODEL").unwrap_or_default();
        let model = raw_model.trim();
        if raw_url.trim().is_empty() && model.is_empty() {
            return Ok(None);
        }
        let mut endpoint = loopback_origin(raw_url.trim())
            .ok_or("LOCAL_RAG_RERANKER_BASE_URL must be an HTTP loopback origin")?;
        endpoint.set_path("/v1/rerank");
        if !valid_model_alias(model) {
            return Err("Set LOCAL_RAG_RERANKER_MODEL to the local model alias");
        }
        let token = std::env::var("LOCAL_RAG_RERANKER_TOKEN")
            .ok()
            .filter(|token| !token.is_empty());
        Ok(Some(Self {
            endpoint,
            token,
            model: model.to_string(),
        }))
    }

    pub(crate) fn model(&self) -> &str {
        &self.model
    }

    pub(crate) fn rank(
        &self,
        query: &str,
        documents: &[String],
    ) -> Result<Vec<RerankScore>, &'static str> {
        let count = documents.len();
        let response: RerankResponse = local_model_json(
            &self.endpoint,
            self.token.as_deref(),
            batch_timeout("LOCAL_RAG_RERANKER_TIMEOUT_SECONDS", count, 10),
            json!({"model": self.model, "query": query, "documents": documents, "top_n": count}),
        )?;
        if response.model != self.model || response.results.len() != count {
            return Err("The local reranker returned an unexpected model or batch size");
        }
        let mut seen = vec![false; count];
        for result in &response.results {
            let Some(was_seen) = seen.get_mut(result.index) else {
                return Err("The local reranker returned an invalid batch index");
            };
            // llama-server forwards the model's rank score and uses -1e6 if
            // the inference call has no score for the candidate.
            if *was_seen
                || !result.relevance_score.is_finite()
                || result.relevance_score == -1_000_000.0
            {
                return Err("The local reranker returned a duplicate or invalid score");
            }
            *was_seen = true;
        }
        let mut scores = response.results;
        scores.sort_by(|left, right| {
            right
                .relevance_score
                .total_cmp(&left.relevance_score)
                .then(left.index.cmp(&right.index))
        });
        if scores
            .iter()
            .any(|result| !(0.0..=1.0).contains(&result.relevance_score))
        {
            for result in &mut scores {
                result.relevance_score = 1.0 / (1.0 + (-result.relevance_score).exp());
            }
        }
        Ok(scores)
    }
}

fn local_model_json<T: DeserializeOwned>(
    endpoint: &Url,
    token: Option<&str>,
    timeout: Duration,
    payload: Value,
) -> Result<T, &'static str> {
    let client = CLIENT
        .get_or_init(|| {
            Client::builder()
                .connect_timeout(Duration::from_secs(1))
                .no_proxy()
                .redirect(reqwest::redirect::Policy::none())
                .build()
        })
        .as_ref()
        .map_err(|_| "Failed to initialize the local model transport")?;
    let request = client
        .post(endpoint.clone())
        .timeout(timeout)
        .header(header::CONTENT_TYPE, "application/json")
        .body(payload.to_string());
    let request = match token {
        Some(token) => request.bearer_auth(token),
        None => request,
    };
    let response = request.send().map_err(|error| {
        if error.is_timeout() {
            "The local model request timed out"
        } else {
            "The local model server is unavailable"
        }
    })?;
    if !response.status().is_success() {
        return Err("The local model server is unavailable");
    }
    let mut data = Vec::new();
    response
        .take(MAX_RESPONSE_BYTES + 1)
        .read_to_end(&mut data)
        .map_err(|_| "The local model response ended unexpectedly")?;
    if data.len() as u64 > MAX_RESPONSE_BYTES {
        return Err("The local model response exceeds its limit");
    }
    serde_json::from_slice(&data).map_err(|_| "The local model response is invalid")
}

fn unpack_vectors(
    batch: EmbeddingBatch,
    model: &str,
    dimensions: usize,
    count: usize,
) -> Result<Vec<Vec<f64>>, &'static str> {
    if batch.model != model || batch.data.len() != count {
        return Err("The local embedding response has an unexpected model or batch size");
    }
    let mut vectors = vec![Vec::new(); count];
    for EmbeddingRow {
        index,
        mut embedding,
    } in batch.data
    {
        let Some(slot) = vectors.get_mut(index).filter(|slot| slot.is_empty()) else {
            return Err("The local embedding response has an invalid batch index");
        };
        if embedding.len() != dimensions {
            return Err("The local embedding response has an unexpected dimension");
        }
        let norm = embedding
            .iter()
            .map(|value| value * value)
            .sum::<f64>()
            .sqrt();
        if !norm.is_finite() || norm <= 0.0 {
            return Err("The local embedding response contains an invalid vector");
        }
        embedding.iter_mut().for_each(|value| *value /= norm);
        *slot = embedding;
    }
    Ok(vectors)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::{Value, json};

    #[test]
    fn batch_deadlines_scale_on_serial_servers_but_remain_bounded() {
        let seconds = |count, minimum| {
            batch_timeout("DEEPSEEK_TEST_UNSET_BATCH_TIMEOUT", count, minimum).as_secs()
        };
        assert_eq!(seconds(1, 5), 5);
        assert_eq!(seconds(1, 10), 10);
        assert_eq!(seconds(5, 5), 25);
        assert_eq!(seconds(MAX_BATCH, 5), 30);
        assert_eq!(seconds(MAX_RERANK_CANDIDATES, 10), 30);
    }

    #[test]
    fn restores_input_order_and_validates_embedding_identity() {
        let unpack = |data: Value| {
            let batch =
                serde_json::from_value(json!({"model": "local/embed", "data": data})).unwrap();
            unpack_vectors(batch, "local/embed", 2, 2)
        };
        assert_eq!(
            unpack(json!([
                {"index": 1, "embedding": [0.0, 2.0]},
                {"index": 0, "embedding": [3.0, 0.0]}
            ]))
            .unwrap(),
            vec![vec![1.0, 0.0], vec![0.0, 1.0]]
        );
        assert!(
            unpack(json!([
                {"index": 0, "embedding": [1.0, 0.0]},
                {"index": 0, "embedding": [0.0, 1.0]}
            ]))
            .is_err()
        );
        assert!(
            unpack(json!([
                {"index": 0, "embedding": [0.0, 0.0]},
                {"index": 1, "embedding": [0.0, 1.0]}
            ]))
            .is_err()
        );
        let unexpected = EmbeddingBatch {
            model: "other/embed".to_string(),
            data: Vec::new(),
        };
        assert!(unpack_vectors(unexpected, "local/embed", 2, 0).is_err());
    }
}
