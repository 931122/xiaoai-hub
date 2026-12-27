use std::collections::HashMap;
use std::time::{Duration, Instant};

use anyhow::{anyhow, bail};
use reqwest::Client;
use serde_json::{json, Value};
use tokio::sync::Mutex;

use crate::config::HaRestConfig;

struct AreaCache {
    base_url: String,
    fetched_at: Instant,
    entity_to_area: HashMap<String, String>,
}

pub struct HaClient {
    http: Client,
    area_cache: Mutex<Option<AreaCache>>,
}

impl HaClient {
    pub fn new(http: Client) -> Self {
        Self {
            http,
            area_cache: Mutex::new(None),
        }
    }

    pub async fn test_connection(&self, cfg: &HaRestConfig) -> anyhow::Result<Value> {
        if cfg.base_url.trim().is_empty() {
            bail!("请先填写 Home Assistant 服务地址");
        }
        if cfg.token.trim().is_empty() {
            bail!("请先填写 Home Assistant 长期访问令牌");
        }
        let started = Instant::now();
        let states = self.fetch_states(cfg).await?;
        let areas = self.fetch_area_map(cfg, true).await;
        let controllable = states
            .iter()
            .filter(|s| {
                let eid = s.get("entity_id").and_then(Value::as_str).unwrap_or("");
                is_controllable_domain(entity_domain(eid))
            })
            .count();
        Ok(json!({
            "ok": true,
            "entity_count": states.len(),
            "controllable_count": controllable,
            "area_mapped_count": areas.len(),
            "latency_ms": started.elapsed().as_millis() as u64,
        }))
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
        let states = self.fetch_states(cfg).await?;
        let area_map = self.fetch_area_map(cfg, false).await;

        let raw_domain = domain_filter.map(str::trim).unwrap_or("");
        let mut results = rank_entities(&states, &area_map, query, raw_domain, false);

        // Many smart wall switches for lights are exposed in HA as `switch.*` instead of `light.*`.
        if results.is_empty() && !raw_domain.is_empty() {
            results = rank_entities(&states, &area_map, query, "", false);
        }

        let matches: Vec<Value> = results.into_iter().take(15).collect();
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
        let eid = entity_id.trim();
        let svc = service.trim();
        let mut eff_domain = domain.trim().to_string();
        // Auto-align domain when LLM calls e.g. light.turn_on on a switch.* entity
        if matches!(svc, "turn_on" | "turn_off" | "toggle") {
            let actual = entity_domain(eid);
            if !actual.is_empty() && eff_domain != "homeassistant" && eff_domain != actual {
                eff_domain = actual.to_string();
            }
        }
        if eff_domain.is_empty() {
            let actual = entity_domain(eid);
            if !actual.is_empty() {
                eff_domain = actual.to_string();
            }
        }
        let url = format!(
            "{}/api/services/{}/{}",
            normalize_ha_base(&cfg.base_url),
            eff_domain,
            svc
        );
        let mut body = match extra {
            Some(Value::Object(m)) => m,
            _ => serde_json::Map::new(),
        };
        if !eid.is_empty() {
            body.insert("entity_id".to_string(), Value::String(eid.to_string()));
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
            "domain": eff_domain,
            "service": svc,
            "entity_id": eid,
            "response_len": text.len()
        }))
    }

    async fn fetch_states(&self, cfg: &HaRestConfig) -> anyhow::Result<Vec<Value>> {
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
        serde_json::from_str(&body).map_err(|e| anyhow!("HA /api/states 非法 JSON: {e}"))
    }

    async fn fetch_area_map(&self, cfg: &HaRestConfig, force: bool) -> HashMap<String, String> {
        let base = normalize_ha_base(&cfg.base_url);
        if !force {
            let guard = self.area_cache.lock().await;
            if let Some(c) = guard.as_ref() {
                if c.base_url == base && c.fetched_at.elapsed() < Duration::from_secs(60) {
                    return c.entity_to_area.clone();
                }
            }
        }

        let tpl = "{% set ns = namespace(m={}) %}{% for a in areas() %}{% set an = area_name(a) %}{% for e in area_entities(a) %}{% set ns.m = dict(ns.m, **{e: an}) %}{% endfor %}{% endfor %}{{ ns.m | to_json }}";
        let url = format!("{base}/api/template");
        let map = match self
            .http
            .post(&url)
            .bearer_auth(cfg.token.trim())
            .timeout(Duration::from_secs(cfg.timeout_secs.clamp(3, 8)))
            .json(&json!({ "template": tpl }))
            .send()
            .await
        {
            Ok(resp) if resp.status().is_success() => resp
                .text()
                .await
                .ok()
                .and_then(|t| serde_json::from_str::<HashMap<String, String>>(&t).ok())
                .unwrap_or_default(),
            _ => HashMap::new(),
        };

        *self.area_cache.lock().await = Some(AreaCache {
            base_url: base,
            fetched_at: Instant::now(),
            entity_to_area: map.clone(),
        });
        map
    }
}

fn entity_domain(entity_id: &str) -> &str {
    entity_id.split('.').next().unwrap_or("")
}

fn is_controllable_domain(domain: &str) -> bool {
    matches!(
        domain,
        "light"
            | "switch"
            | "climate"
            | "cover"
            | "fan"
            | "media_player"
            | "scene"
            | "script"
            | "lock"
            | "vacuum"
            | "humidifier"
            | "water_heater"
            | "button"
            | "input_boolean"
    )
}

fn is_auxiliary_entity(friendly: &str, entity_id: &str) -> bool {
    let lower = format!("{friendly} {entity_id}").to_ascii_lowercase();
    [
        "指示灯",
        "indicator_light",
        "提示音",
        "开发者模式",
        "功率保护",
        "循环任务",
        "断电记忆",
        "物理控制锁",
        "童锁",
        "勿扰",
        "no_disturb",
        "设备确认",
        "identify",
        "睡眠模式",
        "sleep_mode",
        "倒计时",
        "状态灯",
        "红外灯",
        "隐私遮蔽",
        "防拆报警",
    ]
    .iter()
    .any(|kw| lower.contains(kw))
}

fn extract_query_terms(query: &str) -> Vec<String> {
    let mut terms = Vec::new();
    let trimmed = query.trim().to_ascii_lowercase();
    if trimmed.is_empty() {
        return terms;
    }

    // Split on whitespace/punctuation first
    for part in trimmed.split(|c: char| c.is_whitespace() || matches!(c, '的' | ',' | '，' | '/' | '-')) {
        let p = part.trim();
        if p.is_empty() {
            continue;
        }
        // Further separate common device-type suffixes attached to room names (e.g. "北卧室灯" -> "北卧室" + "灯")
        let mut split_done = false;
        for suffix in [
            "吸顶灯", "主灯", "台灯", "吊灯", "筒灯", "射灯", "夜灯", "灯带", "灯光", "空调", "窗帘",
            "插座", "排插", "风扇", "电视", "音箱", "加湿器", "空气净化器", "净化器", "开关", "灯",
        ] {
            if p.len() > suffix.len() && p.ends_with(suffix) {
                let prefix = p[..p.len() - suffix.len()].trim();
                if !prefix.is_empty() {
                    terms.push(prefix.to_string());
                }
                terms.push(suffix.to_string());
                split_done = true;
                break;
            }
        }
        if !split_done {
            terms.push(p.to_string());
        }
    }
    terms
}

fn rank_entities(
    states: &[Value],
    area_map: &HashMap<String, String>,
    query: &str,
    domain_filter: &str,
    strict_domain: bool,
) -> Vec<Value> {
    let q_full = query.trim().to_ascii_lowercase();
    let terms = extract_query_terms(query);
    let mut scored: Vec<(i32, Value)> = Vec::new();

    for item in states {
        let entity_id = item.get("entity_id").and_then(Value::as_str).unwrap_or("");
        let dom = entity_domain(entity_id);
        if !domain_filter.is_empty() {
            let matches_dom = if !strict_domain && domain_filter == "light" {
                dom == "light" || dom == "switch"
            } else {
                dom == domain_filter
            };
            if !matches_dom {
                continue;
            }
        }

        let friendly = item
            .pointer("/attributes/friendly_name")
            .and_then(Value::as_str)
            .unwrap_or("");
        let state = item.get("state").and_then(Value::as_str).unwrap_or("");
        let area = area_map.get(entity_id).map(String::as_str).unwrap_or("");
        let hay = format!("{area} {friendly} {entity_id}").to_ascii_lowercase();

        let mut score: i32 = 0;
        if q_full.is_empty() {
            if !is_controllable_domain(dom) {
                continue;
            }
            score += 10;
        } else {
            let full_hit = hay.contains(&q_full);
            let matched_terms = terms.iter().filter(|t| hay.contains(t.as_str())).count();
            if !full_hit && matched_terms == 0 {
                continue;
            }
            if !full_hit && terms.len() >= 2 && matched_terms < terms.len() {
                // Require all split terms to match unless full query matched, EXCEPT allow area + domain hint (e.g. "北卧室" + "灯" -> switch with "北卧室")
                continue;
            }
            if full_hit {
                score += 100;
            }
            score += (matched_terms as i32) * 35;
            if !area.is_empty() && terms.iter().any(|t| area.to_ascii_lowercase().contains(t.as_str())) {
                score += 25;
            }
        }

        if is_controllable_domain(dom) {
            score += 40;
            if matches!(dom, "light" | "switch" | "climate" | "cover" | "fan") {
                score += 15;
            }
        } else {
            score -= 20;
        }

        if is_auxiliary_entity(friendly, entity_id) {
            score -= 60;
        }
        if matches!(state, "unavailable" | "unknown") {
            score -= 45;
        }

        scored.push((
            score,
            json!({
                "entity_id": entity_id,
                "friendly_name": friendly,
                "area": area,
                "state": state
            }),
        ));
    }

    scored.sort_by(|a, b| b.0.cmp(&a.0));
    scored.into_iter().map(|(_, v)| v).collect()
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
    async fn mock_ha_rest_search_area_switch_light_and_service_align_work() {
        let app = Router::new()
            .route(
                "/api/states",
                get(|headers: HeaderMap| async move {
                    assert_eq!(
                        headers.get("authorization").and_then(|v| v.to_str().ok()),
                        Some("Bearer ha-tok")
                    );
                    Json(json!([
                        {"entity_id": "light.north_indicator", "state": "unavailable", "attributes": {"friendly_name": "北卧室插座 指示灯"}},
                        {"entity_id": "switch.north_lamp", "state": "off", "attributes": {"friendly_name": "北卧室灯 开关 开关"}},
                        {"entity_id": "climate.hualing_ac", "state": "off", "attributes": {"friendly_name": "华凌空调"}}
                    ]))
                }),
            )
            .route(
                "/api/template",
                post(|| async {
                    Json(json!({
                        "switch.north_lamp": "北卧室",
                        "climate.hualing_ac": "北卧室"
                    }))
                }),
            )
            .route(
                "/api/states/switch.north_lamp",
                get(|| async {
                    Json(json!({
                        "entity_id": "switch.north_lamp",
                        "state": "on",
                        "attributes": {"friendly_name": "北卧室灯 开关 开关"}
                    }))
                }),
            )
            .route(
                "/api/services/switch/turn_on",
                post(|Json(body): Json<Value>| async move {
                    assert_eq!(body["entity_id"], "switch.north_lamp");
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

        // 1. Searching "北卧室灯" with domain="light" still ranks available switch.north_lamp #1
        let found_lamp = ha
            .rest_search_entities(&cfg, "北卧室灯", Some("light"))
            .await
            .unwrap();
        assert_eq!(found_lamp["entities"][0]["entity_id"], "switch.north_lamp");
        assert_eq!(found_lamp["entities"][0]["area"], "北卧室");

        // 2. Searching "北卧室空调" matches climate.hualing_ac via HA Area + device suffix split!
        let found_ac = ha
            .rest_search_entities(&cfg, "北卧室空调", None)
            .await
            .unwrap();
        assert_eq!(found_ac["entities"][0]["entity_id"], "climate.hualing_ac");

        // 3. Calling light.turn_on on switch.north_lamp auto-aligns to switch.turn_on!
        let called = ha
            .rest_call_service(&cfg, "light", "turn_on", "switch.north_lamp", None)
            .await
            .unwrap();
        assert_eq!(called["ok"], true);
        assert_eq!(called["domain"], "switch");

        let st = ha.rest_get_state(&cfg, "switch.north_lamp").await.unwrap();
        assert_eq!(st["state"], "on");
        srv.abort();
    }
}
