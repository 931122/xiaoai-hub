use std::time::Duration;

use anyhow::bail;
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
        let url = format!("{}/api/states", cfg.base_url.trim_end_matches('/'));
        let states: Vec<Value> = self
            .http
            .get(&url)
            .bearer_auth(&cfg.token)
            .timeout(Duration::from_secs(cfg.timeout_secs.max(3)))
            .send()
            .await?
            .error_for_status()?
            .json()
            .await?;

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
            cfg.base_url.trim_end_matches('/'),
            entity_id
        );
        let state: Value = self
            .http
            .get(&url)
            .bearer_auth(&cfg.token)
            .timeout(Duration::from_secs(cfg.timeout_secs.max(3)))
            .send()
            .await?
            .error_for_status()?
            .json()
            .await?;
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
            cfg.base_url.trim_end_matches('/'),
            domain,
            service
        );
        let mut body = match extra {
            Some(Value::Object(m)) => m,
            _ => serde_json::Map::new(),
        };
        if !entity_id.is_empty() {
            body.insert("entity_id".to_string(), Value::String(entity_id.to_string()));
        }
        let resp = self
            .http
            .post(&url)
            .bearer_auth(&cfg.token)
            .timeout(Duration::from_secs(cfg.timeout_secs.max(3)))
            .json(&Value::Object(body))
            .send()
            .await?
            .error_for_status()?;
        let text = resp.text().await.unwrap_or_default();
        Ok(json!({
            "ok": true,
            "domain": domain,
            "service": service,
            "entity_id": entity_id,
            "response_len": text.len()
        }))
    }
}
