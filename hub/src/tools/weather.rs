use std::time::Duration;

use anyhow::{anyhow, bail, Context};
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
        if cfg.qweather_url.trim().is_empty() {
            return self.get_weather_open_meteo(cfg, req).await;
        }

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

    async fn get_weather_open_meteo(&self, cfg: &WeatherConfig, req: &str) -> anyhow::Result<Value> {
        let (lat, lon, label) = if req.is_empty() {
            if let Ok((coord, lbl)) = self.auto_ip_location(cfg).await {
                let mut parts = coord.split(',');
                let lon: f64 = parts.next().and_then(|s| s.parse().ok()).unwrap_or(116.4074);
                let lat: f64 = parts.next().and_then(|s| s.parse().ok()).unwrap_or(39.9042);
                (lat, lon, lbl)
            } else if !cfg.default_location.trim().is_empty() {
                self.geocode_open_meteo(cfg, cfg.default_location.trim()).await?
            } else {
                (39.9042, 116.4074, "北京（默认）".to_string())
            }
        } else if let Some((lon, lat)) = parse_lon_lat(req) {
            (lat, lon, req.to_string())
        } else {
            self.geocode_open_meteo(cfg, req).await?
        };

        let mut url = Url::parse("https://api.open-meteo.com/v1/forecast")?;
        url.query_pairs_mut()
            .append_pair("latitude", &format!("{lat:.4}"))
            .append_pair("longitude", &format!("{lon:.4}"))
            .append_pair(
                "daily",
                "weather_code,temperature_2m_max,temperature_2m_min,precipitation_probability_max",
            )
            .append_pair("current", "temperature_2m,relative_humidity_2m,weather_code")
            .append_pair("timezone", "auto")
            .append_pair("forecast_days", "3");
        let data = self.fetch_json(url, cfg).await?;
        Ok(summarize_open_meteo(&data, &label))
    }

    async fn geocode_open_meteo(
        &self,
        cfg: &WeatherConfig,
        city: &str,
    ) -> anyhow::Result<(f64, f64, String)> {
        let mut url = Url::parse("https://geocoding-api.open-meteo.com/v1/search")?;
        url.query_pairs_mut()
            .append_pair("name", city)
            .append_pair("count", "1")
            .append_pair("language", "zh")
            .append_pair("format", "json");
        let data = self.fetch_json(url, cfg).await?;
        let first = data
            .get("results")
            .and_then(Value::as_array)
            .and_then(|arr| arr.first())
            .ok_or_else(|| anyhow!("未找到城市：{city}"))?;
        let lat = first
            .get("latitude")
            .and_then(Value::as_f64)
            .context("地理编码缺少 latitude")?;
        let lon = first
            .get("longitude")
            .and_then(Value::as_f64)
            .context("地理编码缺少 longitude")?;
        let label = ["name", "admin1", "country"]
            .iter()
            .filter_map(|k| first.get(k).and_then(Value::as_str))
            .collect::<Vec<_>>()
            .join(" ");
        Ok((lat, lon, if label.is_empty() { city.to_string() } else { label }))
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
            bail!("IP 定位响应不包含经纬度");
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
        let url = build_qweather_geo_url(&cfg.qweather_url, location)?;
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
        if !status.is_success() {
            let snippet: String = text.chars().take(200).collect();
            bail!("Weather HTTP {status}: {snippet}");
        }
        serde_json::from_str(&text).context("Weather API returned invalid JSON")
    }
}

fn build_qweather_geo_url(qweather_url: &str, location: &str) -> anyhow::Result<Url> {
    let mut url = Url::parse(qweather_url)?;
    let host = url.host_str().unwrap_or("").to_ascii_lowercase();
    if host == "devapi.qweather.com" || host == "api.qweather.com" {
        url.set_host(Some("geoapi.qweather.com"))
            .map_err(|_| anyhow!("invalid geoapi host"))?;
        url.set_path("/v2/city/lookup");
    } else {
        url.set_path("/geo/v2/city/lookup");
    }
    replace_query_pairs(&mut url, &[("location", location), ("number", "1")]);
    Ok(url)
}

fn parse_lon_lat(s: &str) -> Option<(f64, f64)> {
    let mut parts = s.split(',');
    let a: f64 = parts.next()?.trim().parse().ok()?;
    let b: f64 = parts.next()?.trim().parse().ok()?;
    if parts.next().is_some() {
        return None;
    }
    Some((a, b))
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
        "source": "qweather",
        "location": label,
        "updated_at": data.get("updateTime"),
        "forecast": forecast
    })
}

fn summarize_open_meteo(data: &Value, label: &str) -> Value {
    let cur = data.get("current").map(|c| {
        json!({
            "temp_c": c.get("temperature_2m"),
            "humidity": c.get("relative_humidity_2m"),
            "weather": wmo_code_zh(c.get("weather_code").and_then(Value::as_i64).unwrap_or(-1))
        })
    });
    let mut forecast = Vec::new();
    if let Some(daily) = data.get("daily") {
        let dates = daily.get("time").and_then(Value::as_array);
        let codes = daily.get("weather_code").and_then(Value::as_array);
        let tmax = daily.get("temperature_2m_max").and_then(Value::as_array);
        let tmin = daily.get("temperature_2m_min").and_then(Value::as_array);
        let rain = daily
            .get("precipitation_probability_max")
            .and_then(Value::as_array);
        if let Some(dates) = dates {
            for i in 0..dates.len().min(3) {
                let code = codes
                    .and_then(|a| a.get(i))
                    .and_then(Value::as_i64)
                    .unwrap_or(-1);
                forecast.push(json!({
                    "date": dates.get(i),
                    "weather": wmo_code_zh(code),
                    "temp_min_c": tmin.and_then(|a| a.get(i)),
                    "temp_max_c": tmax.and_then(|a| a.get(i)),
                    "rain_prob_pct": rain.and_then(|a| a.get(i)),
                }));
            }
        }
    }
    json!({
        "source": "open-meteo",
        "location": label,
        "current": cur,
        "forecast": forecast
    })
}

fn wmo_code_zh(code: i64) -> &'static str {
    match code {
        0 => "晴",
        1 => "大部晴朗",
        2 => "多云",
        3 => "阴",
        45 | 48 => "雾",
        51 | 53 | 55 => "毛毛雨",
        61 => "小雨",
        63 => "中雨",
        65 => "大雨",
        66 | 67 => "冻雨",
        71 => "小雪",
        73 => "中雪",
        75 | 77 => "大雪",
        80..=82 => "阵雨",
        85 | 86 => "阵雪",
        95..=99 => "雷阵雨",
        _ => "未知",
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::routing::get;
    use axum::{Json, Router};
    use tokio::net::TcpListener;

    #[test]
    fn qweather_geo_url_handles_standard_and_custom_hosts() {
        let std_u = build_qweather_geo_url("https://devapi.qweather.com/v7/weather/3d?key=abc", "杭州").unwrap();
        assert_eq!(std_u.host_str(), Some("geoapi.qweather.com"));
        assert_eq!(std_u.path(), "/v2/city/lookup");
        assert!(std_u.query().unwrap().contains("key=abc"));

        let custom_u = build_qweather_geo_url("https://myhost.qweatherapi.com/v7/weather/3d?key=xyz", "杭州").unwrap();
        assert_eq!(custom_u.host_str(), Some("myhost.qweatherapi.com"));
        assert_eq!(custom_u.path(), "/geo/v2/city/lookup");
    }

    #[tokio::test]
    async fn mock_qweather_city_lookup_and_forecast_work() {
        let app = Router::new()
            .route(
                "/geo/v2/city/lookup",
                get(|| async {
                    Json(json!({
                        "code": "200",
                        "location": [{"id": "101210101", "name": "杭州", "adm1": "浙江省", "country": "中国"}]
                    }))
                }),
            )
            .route(
                "/v7/weather/3d",
                get(|| async {
                    Json(json!({
                        "code": "200",
                        "updateTime": "2026-12-27T14:00+08:00",
                        "daily": [{"fxDate": "2026-12-27", "textDay": "晴", "textNight": "多云", "tempMin": "3", "tempMax": "12"}]
                    }))
                }),
            );
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let srv = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let svc = WeatherService::new(Client::new());
        let cfg = WeatherConfig {
            qweather_url: format!("http://{addr}/v7/weather/3d?key=demo"),
            default_location: "101010100".into(),
            ip_lookup_url: String::new(),
            timeout_secs: 5,
        };
        let out = svc.get_weather(&cfg, "杭州").await.unwrap();
        assert_eq!(out["source"], "qweather");
        assert_eq!(out["forecast"][0]["day"], "晴");
        srv.abort();
    }
}
