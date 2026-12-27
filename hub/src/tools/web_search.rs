use std::time::Duration;

use anyhow::bail;
use reqwest::Client;
use serde_json::{json, Value};

use crate::config::WebSearchConfig;

pub struct WebSearchService {
    http: Client,
}

impl WebSearchService {
    pub fn new(http: Client) -> Self {
        Self { http }
    }

    pub async fn search(
        &self,
        cfg: &WebSearchConfig,
        query: &str,
        topic: Option<&str>,
        time_range: Option<&str>,
        max_results: Option<usize>,
    ) -> anyhow::Result<Value> {
        if !cfg.enabled {
            bail!("联网搜索未启用（请在 config.yaml 配置 agent.web_search.enabled: true 和 api_key）");
        }
        if cfg.api_key.trim().is_empty() {
            bail!("未配置 agent.web_search.api_key");
        }
        let q = query.trim();
        if q.is_empty() {
            bail!("搜索关键词不能为空");
        }

        let mut body = json!({
            "api_key": cfg.api_key,
            "query": q,
            "max_results": max_results.unwrap_or(cfg.max_results).clamp(1, 5),
            "search_depth": if cfg.search_depth.trim().is_empty() { "basic" } else { cfg.search_depth.trim() },
            "include_answer": true,
        });
        if let Some(t) = topic.filter(|s| !s.trim().is_empty()) {
            body["topic"] = Value::String(t.trim().to_string());
        }
        if let Some(tr) = time_range.filter(|s| !s.trim().is_empty()) {
            body["time_range"] = Value::String(tr.trim().to_string());
        }

        let resp = self
            .http
            .post(&cfg.tavily_url)
            .timeout(Duration::from_secs(cfg.timeout_secs.max(5)))
            .json(&body)
            .send()
            .await?;
        let status = resp.status();
        let data: Value = resp.json().await?;
        if !status.is_success() {
            bail!("Tavily HTTP {status}: {data}");
        }

        let results: Vec<Value> = data
            .get("results")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default()
            .into_iter()
            .take(5)
            .map(|r| {
                let content = r.get("content").and_then(Value::as_str).unwrap_or("");
                let snippet: String = content.chars().take(280).collect();
                json!({
                    "title": r.get("title"),
                    "url": r.get("url"),
                    "snippet": snippet
                })
            })
            .collect();

        Ok(json!({
            "answer": data.get("answer"),
            "results": results
        }))
    }
}
