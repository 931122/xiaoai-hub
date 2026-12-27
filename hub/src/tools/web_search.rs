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
        let text = resp.text().await.unwrap_or_default();
        if !status.is_success() {
            let snippet: String = text.chars().take(240).collect();
            bail!("Tavily HTTP {status}: {snippet}");
        }
        let data: Value = serde_json::from_str(&text)
            .map_err(|e| anyhow::anyhow!("Tavily 返回非 JSON ({status}): {e}"))?;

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

#[cfg(test)]
mod tests {
    use super::*;
    use axum::routing::post;
    use axum::{Json, Router};
    use tokio::net::TcpListener;

    #[tokio::test]
    async fn mock_tavily_search_and_error_handling_work() {
        let app = Router::new().route(
            "/search",
            post(|Json(req): Json<Value>| async move {
                assert_eq!(req["api_key"], "tvly-test");
                assert_eq!(req["query"], "Rust 2026");
                Json(json!({
                    "answer": "Rust is fast.",
                    "results": [
                        {"title": "Rust Lang", "url": "https://rust-lang.org", "content": "Systems programming language."}
                    ]
                }))
            }),
        );
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let srv = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let svc = WebSearchService::new(Client::new());
        let cfg = WebSearchConfig {
            enabled: true,
            tavily_url: format!("http://{addr}/search"),
            api_key: "tvly-test".into(),
            max_results: 3,
            search_depth: "basic".into(),
            timeout_secs: 5,
        };
        let out = svc
            .search(&cfg, "Rust 2026", Some("news"), Some("week"), None)
            .await
            .unwrap();
        assert_eq!(out["answer"], "Rust is fast.");
        assert_eq!(out["results"][0]["title"], "Rust Lang");
        srv.abort();
    }
}
