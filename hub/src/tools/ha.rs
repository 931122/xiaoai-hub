use std::time::Duration;

use anyhow::{anyhow, bail};
use reqwest::Client;
use serde_json::{json, Value};

use crate::config::HaRestConfig;

pub struct HaClient {
    http: Client,
}

impl HaClient {
    pub fn new(http: Client) -> Self {
        Self { http }
    }

    pub async fn rest_search_entities(
        &self,
        cfg: &HaRestConfig,
        query: &str,
        domain_filter: Option<&str>,
    ) -> anyhow::Result<Value> {
        if !cfg.enabled {
            bail!("Home Assistant REST API 未启用");
        }
        let url = format!("{}/api/states", normalize_ha_base(&cfg.base_url));
        let resp = self
            .http
            .get(&url)
            .bearer_auth(cfg.token.trim())
            .timeout(Duration::from_secs(cfg.timeout_secs.max(3)))
            .send()
            .await?;
        let status = resp.status();
        let body = resp.text().await.unwrap_or_default();
        if !status.is_success() {
            let snippet: String = body.chars().take(200).collect();
            bail!("Home Assistant HTTP {status}: {snippet}");
        }
        let states: Vec<Value> =
            serde_json::from_str(&body).map_err(|e| anyhow!("HA /api/states 非法 JSON: {e}"))?;

        let q = query.trim().to_ascii_lowercase();
        let mut matches = Vec::new();
        for item in states {
            let entity_id = item.get("entity_id").and_then(Value::as_str).unwrap_or("");
            if let Some(df) = domain_filter {
                if !df.is_empty() && !entity_id.starts_with(&format!("{df}.")) {
                    continue;
                }
            }
            let friendly = item
                .pointer("/attributes/friendly_name")
                .and_then(Value::as_str)
                .unwrap_or("");
            let state = item.get("state").and_then(Value::as_str).unwrap_or("");
            let hay = format!("{} {}", entity_id, friendly).to_ascii_lowercase();
            if q.is_empty() || hay.contains(&q) {
                matches.push(json!({
                    "entity_id": entity_id,
                    "friendly_name": friendly,
                    "state": state
                }));
                if matches.len() >= 15 {
                    break;
                }
            }
        }
        Ok(json!({ "count": matches.len(), "entities": matches }))
    }

    pub async fn rest_get_state(&self, cfg: &HaRestConfig, entity_id: &str) -> anyhow::Result<Value> {
        if !cfg.enabled {
            bail!("Home Assistant REST API 未启用");
        }
        let url = format!(
            "{}/api/states/{}",
            normalize_ha_base(&cfg.base_url),
            entity_id.trim()
        );
        let resp = self
            .http
            .get(&url)
            .bearer_auth(cfg.token.trim())
            .timeout(Duration::from_secs(cfg.timeout_secs.max(3)))
            .send()
            .await?;
        let status = resp.status();
        let body = resp.text().await.unwrap_or_default();
        if !status.is_success() {
            let snippet: String = body.chars().take(200).collect();
            bail!("Home Assistant HTTP {status}: {snippet}");
        }
        let state: Value =
            serde_json::from_str(&body).map_err(|e| anyhow!("HA state 非法 JSON: {e}"))?;
        Ok(json!({
            "entity_id": state.get("entity_id"),
            "state": state.get("state"),
            "friendly_name": state.pointer("/attributes/friendly_name"),
            "attributes": state.get("attributes")
        }))
    }

    pub async fn rest_call_service(
        &self,
        cfg: &HaRestConfig,
        domain: &str,
        service: &str,
        entity_id: &str,
        extra: Option<Value>,
    ) -> anyhow::Result<Value> {
        if !cfg.enabled {
            bail!("Home Assistant REST API 未启用");
        }
        let url = format!(
            "{}/api/services/{}/{}",
            normalize_ha_base(&cfg.base_url),
            domain.trim(),
            service.trim()
        );
        let mut body = match extra {
            Some(Value::Object(m)) => m,
            _ => serde_json::Map::new(),
        };
        if !entity_id.trim().is_empty() {
            body.insert(
                "entity_id".to_string(),
                Value::String(entity_id.trim().to_string()),
            );
        }
        let resp = self
            .http
            .post(&url)
            .bearer_auth(cfg.token.trim())
            .timeout(Duration::from_secs(cfg.timeout_secs.max(3)))
            .json(&Value::Object(body))
            .send()
            .await?;
        let status = resp.status();
        let text = resp.text().await.unwrap_or_default();
        if !status.is_success() {
            let snippet: String = text.chars().take(200).collect();
            bail!("Home Assistant HTTP {status}: {snippet}");
        }
        Ok(json!({
            "ok": true,
            "domain": domain,
            "service": service,
            "entity_id": entity_id,
            "response_len": text.len()
        }))
    }
}

fn normalize_ha_base(base_url: &str) -> String {
    let trimmed = base_url.trim().trim_end_matches('/');
    trimmed
        .strip_suffix("/api")
        .unwrap_or(trimmed)
        .trim_end_matches('/')
        .to_string()
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::http::HeaderMap;
    use axum::routing::{get, post};
    use axum::{Json, Router};
    use tokio::net::TcpListener;

    #[tokio::test]
    async fn mock_ha_rest_search_state_and_service_work() {
        let app = Router::new()
            .route(
                "/api/states",
                get(|headers: HeaderMap| async move {
                    assert_eq!(
                        headers.get("authorization").and_then(|v| v.to_str().ok()),
                        Some("Bearer ha-tok")
                    );
                    Json(json!([
                        {"entity_id": "light.living_room", "state": "off", "attributes": {"friendly_name": "客厅主灯"}},
                        {"entity_id": "climate.bedroom", "state": "cool", "attributes": {"friendly_name": "卧室空调"}}
                    ]))
                }),
            )
            .route(
                "/api/states/light.living_room",
                get(|| async {
                    Json(json!({
                        "entity_id": "light.living_room",
                        "state": "on",
                        "attributes": {"friendly_name": "客厅主灯", "brightness": 200}
                    }))
                }),
            )
            .route(
                "/api/services/light/turn_on",
                post(|Json(body): Json<Value>| async move {
                    assert_eq!(body["entity_id"], "light.living_room");
                    assert_eq!(body["brightness"], 200);
                    Json(json!([]))
                }),
            );
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let srv = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let ha = HaClient::new(Client::new());
        let cfg = HaRestConfig {
            enabled: true,
            base_url: format!("http://{addr}/api/"),
            token: "ha-tok".into(),
            timeout_secs: 5,
        };
        let found = ha
            .rest_search_entities(&cfg, "客厅", Some("light"))
            .await
            .unwrap();
        assert_eq!(found["count"], 1);
        assert_eq!(found["entities"][0]["entity_id"], "light.living_room");

        let called = ha
            .rest_call_service(
                &cfg,
                "light",
                "turn_on",
                "light.living_room",
                Some(json!({"brightness": 200})),
            )
            .await
            .unwrap();
        assert_eq!(called["ok"], true);

        let st = ha.rest_get_state(&cfg, "light.living_room").await.unwrap();
        assert_eq!(st["state"], "on");
        srv.abort();
    }
}
