use std::time::Duration;

use anyhow::Context;
use reqwest::Client;
use serde_json::{json, Value};
use url::Url;

use crate::config::WeatherConfig;

pub struct WeatherService {
    http: Client,
}

impl WeatherService {
    pub fn new(http: Client) -> Self {
        Self { http }
    }

    pub async fn get_weather(&self, cfg: &WeatherConfig, requested_location: &str) -> anyhow::Result<Value> {
        let req = requested_location.trim();
        anyhow::ensure!(
            !cfg.qweather_url.trim().is_empty(),
            "未配置 agent.weather.qweather_url，请先在 config.yaml 中填写和风天气 URL"
        );

        let (location, label) = if req.is_empty() {
            self.auto_ip_location(cfg).await.unwrap_or_else(|err| {
                (
                    cfg.default_location.clone(),
                    format!("默认位置 {} ({err})", cfg.default_location),
                )
            })
        } else if looks_like_qweather_location(req) {
            (req.to_string(), req.to_string())
        } else {
            self.lookup_city(cfg, req).await.unwrap_or_else(|err| {
                (req.to_string(), format!("{req} ({err})"))
            })
        };

        let mut url = Url::parse(&cfg.qweather_url)?;
        replace_query_pairs(&mut url, &[("location", &location)]);
        let data = self.fetch_json(url, cfg).await?;
        Ok(summarize_daily_weather(&data, &label))
    }

    async fn auto_ip_location(&self, cfg: &WeatherConfig) -> anyhow::Result<(String, String)> {
        let data: Value = self
            .http
            .get(&cfg.ip_lookup_url)
            .timeout(Duration::from_secs(cfg.timeout_secs.max(3)))
            .send()
            .await?
            .error_for_status()?
            .json()
            .await?;
        let lat = data
            .get("latitude")
            .or_else(|| data.get("lat"))
            .and_then(Value::as_f64);
        let lon = data
            .get("longitude")
            .or_else(|| data.get("lon"))
            .and_then(Value::as_f64);
        let (Some(lat), Some(lon)) = (lat, lon) else {
            anyhow::bail!("IP 定位响应不包含经纬度");
        };
        let label = [
            data.get("city").and_then(Value::as_str),
            data.get("region")
                .or_else(|| data.get("regionName"))
                .and_then(Value::as_str),
            data.get("country_name")
                .or_else(|| data.get("country"))
                .and_then(Value::as_str),
        ]
        .into_iter()
        .flatten()
        .collect::<Vec<_>>()
        .join(" ");
        Ok((format!("{lon:.4},{lat:.4}"), label))
    }

    async fn lookup_city(&self, cfg: &WeatherConfig, location: &str) -> anyhow::Result<(String, String)> {
        let mut url = Url::parse(&cfg.qweather_url)?;
        url.set_path("/geo/v2/city/lookup");
        replace_query_pairs(&mut url, &[("location", location), ("number", "1")]);
        let data = self.fetch_json(url, cfg).await?;
        let item = data
            .get("location")
            .and_then(Value::as_array)
            .and_then(|arr| arr.first())
            .context("和风城市查询无结果")?;
        let resolved = item
            .get("id")
            .and_then(Value::as_str)
            .map(ToString::to_string)
            .or_else(|| {
                let lon = item.get("lon")?.as_str()?;
                let lat = item.get("lat")?.as_str()?;
                Some(format!("{lon},{lat}"))
            })
            .context("城市结果缺少 id 和坐标")?;
        let label = ["name", "adm2", "adm1", "country"]
            .iter()
            .filter_map(|k| item.get(k).and_then(Value::as_str))
            .collect::<Vec<_>>()
            .join(" ");
        Ok((resolved, label))
    }

    async fn fetch_json(&self, url: Url, cfg: &WeatherConfig) -> anyhow::Result<Value> {
        let resp = self
            .http
            .get(url)
            .timeout(Duration::from_secs(cfg.timeout_secs.max(3)))
            .send()
            .await?;
        let status = resp.status();
        let text = resp.text().await?;
        anyhow::ensure!(status.is_success(), "QWeather HTTP {status}: {}", &text[..text.len().min(200)]);
        serde_json::from_str(&text).context("QWeather returned invalid JSON")
    }
}

fn looks_like_qweather_location(s: &str) -> bool {
    s.contains(',') || s.chars().all(|c| c.is_ascii_digit())
}

fn replace_query_pairs(url: &mut Url, replacements: &[(&str, &str)]) {
    let mut pairs: Vec<(String, String)> = url
        .query_pairs()
        .filter(|(k, _)| !replacements.iter().any(|(n, _)| k == *n))
        .map(|(k, v)| (k.into_owned(), v.into_owned()))
        .collect();
    for (k, v) in replacements {
        pairs.push(((*k).to_string(), (*v).to_string()));
    }
    url.set_query(None);
    url.query_pairs_mut().extend_pairs(pairs);
}

fn summarize_daily_weather(data: &Value, label: &str) -> Value {
    let Some(daily) = data.get("daily").and_then(Value::as_array) else {
        return json!({"location": label, "raw": data});
    };
    let forecast: Vec<Value> = daily
        .iter()
        .take(3)
        .map(|item| {
            json!({
                "date": item.get("fxDate"),
                "day": item.get("textDay"),
                "night": item.get("textNight"),
                "temp_min_c": item.get("tempMin"),
                "temp_max_c": item.get("tempMax"),
                "humidity": item.get("humidity"),
                "wind": item.get("windDirDay"),
                "wind_scale": item.get("windScaleDay"),
            })
        })
        .collect();
    json!({
        "location": label,
        "updated_at": data.get("updateTime"),
        "forecast": forecast
    })
}
