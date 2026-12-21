// Open-Meteo プロバイダー実装。
// API キー不要、世界対応、JSON で返ってくるシンプルな仕様。
// https://open-meteo.com/en/docs

use anyhow::{Context, Result};
use async_trait::async_trait;
use chrono::{DateTime, Local, NaiveDate, NaiveDateTime, TimeZone};
use serde::Deserialize;
use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use super::jma::{blend, lonlat_to_tile, sample_bilinear};
use super::radar_view::{
    TileLayer, TileOffset, ViewBounds, clamp_aspect, compose_radar_image, fetch_tiles_around,
    map_tile_or_warn,
};
use super::{CurrentWeather, DailyPoint, HourlyPoint, RadarGrid, WeatherIcon, WeatherProvider};

const API_BASE: &str = "https://api.open-meteo.com/v1/forecast";
/// RainViewer 無料 API の最大ズーム。z>=8 は世界中どこでも "Zoom Level Not Supported"
/// の placeholder 画像が返り、雨雲として合成されてしまうため、この値を超えないこと。
/// （有料の Maps API なら z=12 まで対応するが、無料枠の間はここで固定する）
const RAINVIEWER_MAX_ZOOM: u8 = 7;

/// 雨雲タイルの取得ズームを RainViewer 無料 API の上限に制限する。
fn rainviewer_zoom(zoom: u8) -> u8 {
    zoom.min(RAINVIEWER_MAX_ZOOM)
}

type MapTileKey = (&'static str, u8, u32, u32);

pub struct OpenMeteo {
    client: reqwest::Client,
    /// OpenStreetMap/CARTO/GSI 等の地図画像をキャッシュ。スタイル別キー。
    map_image_cache: Arc<Mutex<HashMap<MapTileKey, Arc<image::RgbaImage>>>>,
    /// OpenFreeMap Liberty の style/MVT レンダラー。
    openfreemap: super::openfreemap::OpenFreeMapRenderer,
    /// 地図スタイル（外国ではOpenFreeMapまたは旧設定のOpenStreetMapを使用）
    map_style: Arc<Mutex<crate::config::MapStyle>>,
    /// CARTO Voyager用APIキー。ログやキャッシュ識別子には含めない。
    carto_api_key: Arc<Mutex<Option<String>>>,
    /// 天気テキスト等の表示言語
    language: Arc<Mutex<crate::i18n::Language>>,
}

impl OpenMeteo {
    pub fn new() -> Self {
        let client = reqwest::Client::builder()
            .user_agent(format!(
                "termrain/{} (+https://github.com/iorinu/termrain)",
                env!("CARGO_PKG_VERSION")
            ))
            .timeout(std::time::Duration::from_secs(20))
            .build()
            .expect("reqwest クライアントの構築に失敗");
        Self::from_client(client)
    }

    fn from_client(client: reqwest::Client) -> Self {
        Self {
            openfreemap: super::openfreemap::OpenFreeMapRenderer::new(client.clone()),
            client,
            map_image_cache: Arc::new(Mutex::new(HashMap::new())),
            map_style: Arc::new(Mutex::new(crate::config::MapStyle::OpenFreeMap)),
            carto_api_key: Arc::new(Mutex::new(None)),
            language: Arc::new(Mutex::new(crate::i18n::Language::default())),
        }
    }

    pub fn set_language(&self, lang: crate::i18n::Language) {
        *self.language.lock().unwrap() = lang;
    }

    pub fn set_map_style(&self, style: crate::config::MapStyle) {
        // 地理院系は日本限定なので外国では OpenFreeMap に fallback
        let effective = match style {
            crate::config::MapStyle::GsiStd | crate::config::MapStyle::GsiPhoto => {
                crate::config::MapStyle::OpenFreeMap
            }
            s => s,
        };
        *self.map_style.lock().unwrap() = effective;
    }

    pub fn set_carto_api_key(&self, api_key: Option<String>) {
        *self.carto_api_key.lock().unwrap() = api_key;
    }

    pub fn set_open_free_map_road_scale(&self, scale: f64) {
        self.openfreemap.set_road_scale(scale);
    }

    async fn fetch_map_image(&self, z: u8, x: u32, y: u32) -> Result<Arc<image::RgbaImage>> {
        let style = *self.map_style.lock().unwrap();
        let carto_api_key = self.carto_api_key.lock().unwrap().clone();
        let language = *self.language.lock().unwrap();
        super::ensure_map_tile_access(style, carto_api_key.as_deref(), language)?;
        let key = (style.cache_key(), z, x, y);
        if let Some(g) = self.map_image_cache.lock().unwrap().get(&key).cloned() {
            return Ok(g);
        }
        let arc = if style == crate::config::MapStyle::OpenFreeMap {
            self.openfreemap.render_tile(z, x, y).await?
        } else {
            let url =
                super::build_map_tile_url(style, z, x, y, carto_api_key.as_deref(), language)?;
            let resp = self
                .client
                .get(&url)
                .send()
                .await
                .map_err(|error| super::sanitize_carto_tile_error(style, error.into()))?;
            let img = if resp.status().is_success() {
                let bytes = resp
                    .bytes()
                    .await
                    .map_err(|error| super::sanitize_carto_tile_error(style, error.into()))?;
                image::load_from_memory(&bytes)
                    .context("地図タイルデコード失敗")?
                    .to_rgba8()
            } else {
                image::RgbaImage::from_pixel(256, 256, image::Rgba([240, 240, 240, 255]))
            };
            Arc::new(img)
        };
        self.map_image_cache
            .lock()
            .unwrap()
            .insert(key, arc.clone());
        Ok(arc)
    }
}

impl Default for OpenMeteo {
    fn default() -> Self {
        Self::new()
    }
}

// ===== レスポンスの型 =====
//
// JSON のフィールドをそのまま映す構造体。
// serde の rename_all を使わず、API 側のキーがスネークケースなのでそのままで OK。

#[derive(Debug, Deserialize)]
struct ForecastResponse {
    /// timezone=auto を指定すると返ってくる現地タイムゾーンのオフセット (秒)。
    /// 例: パリ夏時間なら 7200。これを使って current/hourly の time を UTC に直す。
    #[serde(default)]
    utc_offset_seconds: Option<i32>,
    current: Option<CurrentBlock>,
    hourly: Option<HourlyBlock>,
    daily: Option<DailyBlock>,
}

#[derive(Debug, Deserialize)]
struct CurrentBlock {
    time: String,
    temperature_2m: f64,
    relative_humidity_2m: Option<f64>,
    weather_code: u32,
    wind_speed_10m: Option<f64>,
    wind_direction_10m: Option<f64>,
}

#[derive(Debug, Deserialize)]
struct HourlyBlock {
    time: Vec<String>,
    temperature_2m: Vec<f64>,
    precipitation: Vec<f64>,
    precipitation_probability: Option<Vec<Option<f64>>>,
    weather_code: Option<Vec<u32>>,
}

#[derive(Debug, Deserialize)]
struct DailyBlock {
    time: Vec<String>,
    weather_code: Vec<u32>,
    temperature_2m_max: Vec<Option<f64>>,
    temperature_2m_min: Vec<Option<f64>>,
    precipitation_probability_max: Option<Vec<Option<f64>>>,
}

// ===== WMO 天気コード → アイコン / 文字列 =====
// https://open-meteo.com/en/docs (Weather variable documentation)
fn wmo_to_icon(code: u32) -> WeatherIcon {
    match code {
        0 => WeatherIcon::Sunny,
        1..=2 => WeatherIcon::PartlyCloudy,
        3 => WeatherIcon::Cloudy,
        45 | 48 => WeatherIcon::Cloudy, // 霧
        51..=67 | 80..=82 => WeatherIcon::Rain,
        71..=77 | 85 | 86 => WeatherIcon::Snow,
        95..=99 => WeatherIcon::Thunder,
        _ => WeatherIcon::Unknown,
    }
}

fn wmo_to_text(code: u32, lang: crate::i18n::Language) -> &'static str {
    match (lang, code) {
        (crate::i18n::Language::Japanese, c) => match c {
            0 => "快晴",
            1 => "晴れ",
            2 => "晴れ時々曇り",
            3 => "曇り",
            45 | 48 => "霧",
            51 | 53 | 55 => "霧雨",
            61 | 63 | 65 => "雨",
            66 | 67 => "凍雨",
            71 | 73 | 75 => "雪",
            77 => "霧雪",
            80..=82 => "にわか雨",
            85 | 86 => "にわか雪",
            95 => "雷雨",
            96 | 99 => "雷雨（雹あり）",
            _ => "不明",
        },
        (crate::i18n::Language::English, c) => match c {
            0 => "Clear",
            1 => "Mostly clear",
            2 => "Partly cloudy",
            3 => "Cloudy",
            45 | 48 => "Fog",
            51 | 53 | 55 => "Drizzle",
            61 | 63 | 65 => "Rain",
            66 | 67 => "Freezing rain",
            71 | 73 | 75 => "Snow",
            77 => "Snow grains",
            80..=82 => "Showers",
            85 | 86 => "Snow showers",
            95 => "Thunderstorm",
            96 | 99 => "Thunderstorm w/ hail",
            _ => "Unknown",
        },
    }
}

/// Open-Meteo の現地時刻文字列 + UTC オフセット → 絶対時刻を保った Local DateTime。
///
/// timezone=auto を付けると Open-Meteo は **その地点の現地時刻** を返してくる
/// （例: パリの "2026-06-08T18:00" = UTC 16:00）。これを単純に Local 解釈すると
/// ユーザーの Local とずれて「観測時刻が古すぎる」ような表示バグになる。
///
/// utc_offset_seconds を使って一旦 FixedOffset に変換 → ユーザー Local に直すことで
/// 絶対時刻を保ったまま表示できる（パリの 18:00 → 日本では 01:00 と表示）。
fn parse_local_with_offset(s: &str, offset_seconds: Option<i32>) -> Result<DateTime<Local>> {
    let ndt = NaiveDateTime::parse_from_str(s, "%Y-%m-%dT%H:%M")
        .with_context(|| format!("時刻パース失敗: {s}"))?;
    let offset = offset_seconds.unwrap_or(0);
    let fixed = chrono::FixedOffset::east_opt(offset).context("invalid UTC offset")?;
    let dt = fixed
        .from_local_datetime(&ndt)
        .single()
        .context("ローカル時刻の単一解決に失敗")?;
    Ok(dt.with_timezone(&Local))
}

fn convert_current_weather(
    resp: ForecastResponse,
    lang: crate::i18n::Language,
) -> Result<CurrentWeather> {
    let offset = resp.utc_offset_seconds;
    let cur = resp.current.context("Open-Meteo: current が無い")?;
    Ok(CurrentWeather {
        observed_at: parse_local_with_offset(&cur.time, offset)?,
        condition: wmo_to_text(cur.weather_code, lang).to_string(),
        icon: wmo_to_icon(cur.weather_code),
        temperature_c: cur.temperature_2m,
        humidity_pct: cur.relative_humidity_2m,
        wind_speed_ms: cur.wind_speed_10m,
        wind_direction_deg: cur.wind_direction_10m,
    })
}

fn convert_hourly(resp: ForecastResponse) -> Result<Vec<HourlyPoint>> {
    let offset = resp.utc_offset_seconds;
    let h = resp.hourly.context("Open-Meteo: hourly が無い")?;
    let mut out = Vec::with_capacity(h.time.len());
    for i in 0..h.time.len() {
        let icon = h
            .weather_code
            .as_ref()
            .and_then(|v| v.get(i).copied())
            .map(wmo_to_icon)
            .unwrap_or(WeatherIcon::Unknown);
        out.push(HourlyPoint {
            time: parse_local_with_offset(&h.time[i], offset)?,
            temperature_c: h.temperature_2m[i],
            precipitation_mm: h.precipitation[i],
            precipitation_prob_pct: h
                .precipitation_probability
                .as_ref()
                .and_then(|v| v.get(i).copied().flatten()),
            icon,
        });
    }
    Ok(out)
}

fn convert_daily(resp: ForecastResponse, lang: crate::i18n::Language) -> Result<Vec<DailyPoint>> {
    let d = resp.daily.context("Open-Meteo: daily が無い")?;
    let mut out = Vec::with_capacity(d.time.len());
    for i in 0..d.time.len() {
        let date = NaiveDate::parse_from_str(&d.time[i], "%Y-%m-%d")?;
        let code = d.weather_code[i];
        out.push(DailyPoint {
            date,
            condition: wmo_to_text(code, lang).into(),
            icon: wmo_to_icon(code),
            temp_max_c: d.temperature_2m_max[i],
            temp_min_c: d.temperature_2m_min[i],
            precipitation_prob_pct: d
                .precipitation_probability_max
                .as_ref()
                .and_then(|v| v.get(i).copied().flatten()),
        });
    }
    Ok(out)
}

#[async_trait]
impl WeatherProvider for OpenMeteo {
    fn name(&self) -> &'static str {
        // 天気予報は Open-Meteo、雨雲レーダーは RainViewer のタイル画像を使う
        "Open-Meteo + RainViewer"
    }

    fn radar_offset_range(&self) -> (i32, i32) {
        // RainViewer 無料枠は past のみ（最大 12 フレーム = 過去 2 時間）。
        // 未来予測の nowcast は有料プランでないと安定して取れないため、
        // 再生範囲を「過去〜現在」だけにする。
        (-12, 0)
    }

    async fn current(&self, lat: f64, lon: f64) -> Result<CurrentWeather> {
        let url = format!(
            "{API_BASE}?latitude={lat}&longitude={lon}\
             &current=temperature_2m,relative_humidity_2m,weather_code,wind_speed_10m,wind_direction_10m\
             &timezone=auto"
        );
        let resp: ForecastResponse = self
            .client
            .get(&url)
            .send()
            .await?
            .error_for_status()?
            .json()
            .await?;
        convert_current_weather(resp, *self.language.lock().unwrap())
    }

    async fn hourly(&self, lat: f64, lon: f64) -> Result<Vec<HourlyPoint>> {
        let url = format!(
            "{API_BASE}?latitude={lat}&longitude={lon}\
             &hourly=temperature_2m,precipitation,precipitation_probability,weather_code\
             &forecast_days=2&timezone=auto"
        );
        let resp: ForecastResponse = self
            .client
            .get(&url)
            .send()
            .await?
            .error_for_status()?
            .json()
            .await?;
        convert_hourly(resp)
    }

    async fn daily(&self, lat: f64, lon: f64) -> Result<Vec<DailyPoint>> {
        let url = format!(
            "{API_BASE}?latitude={lat}&longitude={lon}\
             &daily=weather_code,temperature_2m_max,temperature_2m_min,precipitation_probability_max\
             &forecast_days=7&timezone=auto"
        );
        let resp: ForecastResponse = self
            .client
            .get(&url)
            .send()
            .await?
            .error_for_status()?
            .json()
            .await?;
        convert_daily(resp, *self.language.lock().unwrap())
    }

    async fn radar(
        &self,
        lat: f64,
        lon: f64,
        zoom: u8,
        time_offset: i32,
        aspect: f64,
    ) -> Result<RadarGrid> {
        let style = *self.map_style.lock().unwrap();
        let carto_api_key = self.carto_api_key.lock().unwrap().clone();
        let language = *self.language.lock().unwrap();
        // 地図タイル取得前にキーを検証し、未認証のCARTOアクセスを発生させない。
        super::ensure_map_tile_access(style, carto_api_key.as_deref(), language)?;

        let aspect = clamp_aspect(aspect);
        // 雨雲: RainViewer のタイル画像 (世界対応・無料・レート制限ゆるい)
        // 地図: OpenFreeMap Liberty / OpenStreetMap / CARTO Voyager (世界対応)
        // Open-Meteo の多地点 precipitation は無料枠のレート制限がきつくて
        // 512地点クエリだとすぐ 429 になるので RainViewer に切り替えた。
        let map_z: u8 = zoom.min(13);
        // RainViewer の Free Weather Maps API が対応する最大ズームに制限する。
        // 1タイル ~80km 相当だが、雨雲の広域分布を見る用途には十分。
        let radar_z = rainviewer_zoom(zoom);
        let (_, mcx, mcy) = lonlat_to_tile(lon, lat, map_z);
        let (_, rcx, rcy) = lonlat_to_tile(lon, lat, radar_z);
        let view = ViewBounds::around(lat, lon, map_z, aspect);

        // ---- RainViewer の利用可能フレーム一覧と地図タイルを並列取得 ----
        // RainViewer のインデックス JSON は ~数KB の軽いリクエスト。
        // past: 過去2時間分（10分刻み、最大12フレーム）
        // nowcast: 未来30分分（10分刻み、3フレーム）
        let index_fut = self
            .client
            .get("https://api.rainviewer.com/public/weather-maps.json")
            .send();
        let map_tiles_fut = fetch_tiles_around(mcx, mcy, move |x, y| async move {
            let result = self.fetch_map_image(map_z, x, y).await;
            map_tile_or_warn(result, &self.map_style, map_z, x, y)
        });
        let (index_resp, map_imgs) = tokio::join!(index_fut, map_tiles_fut);
        let index: RvIndex = index_resp?.error_for_status()?.json().await?;

        let frame = pick_rainviewer_frame(&index.radar, time_offset)?;
        let tile_url_base = format!("{}{}", index.host, frame.path);
        let radar_imgs = self
            .fetch_rainviewer_tiles(&tile_url_base, radar_z, (rcx, rcy), &view, (lon, lat))
            .await;

        let observed_at = chrono::DateTime::from_timestamp(frame.time, 0)
            .map(|dt| dt.with_timezone(&Local))
            .unwrap_or_else(Local::now);

        // RainViewer は数値ではなく事前色付け画像なので、降水量グリッドは不要。
        // RadarGrid の互換性のため空グリッドで埋める。
        let width: usize = 32;
        let height: usize = 16;
        let data = vec![vec![0.0f64; width]; height];

        let composite_image = build_composite_image_rv(
            aspect,
            &view,
            (lon, lat),
            TileLayer {
                z: map_z,
                cx: mcx,
                cy: mcy,
                tiles: &map_imgs,
            },
            TileLayer {
                z: radar_z,
                cx: rcx,
                cy: rcy,
                tiles: &radar_imgs,
            },
        );

        Ok(RadarGrid {
            width,
            height,
            data,
            map_dots: Vec::new(),
            composite_image,
            bounds: view.as_grid_bounds(),
            observed_at,
        })
    }

    fn set_map_style(&self, style: crate::config::MapStyle) {
        Self::set_map_style(self, style);
    }

    fn set_carto_api_key(&self, api_key: Option<String>) {
        Self::set_carto_api_key(self, api_key);
    }

    fn set_open_free_map_road_scale(&self, scale: f64) {
        Self::set_open_free_map_road_scale(self, scale);
    }
    fn set_language(&self, lang: crate::i18n::Language) {
        Self::set_language(self, lang);
    }
}

// ===== RainViewer のレスポンス型 =====
//
// インデックス JSON 例:
// {
//   "version": "2.0",
//   "generated": 1700000000,
//   "host": "https://tilecache.rainviewer.com",
//   "radar": {
//     "past": [{"time": 1699999000, "path": "/v2/radar/1699999000"}, ...],
//     "nowcast": [{"time": 1700000600, "path": "/v2/radar/nowcast_xxx"}, ...]
//   }
// }
#[derive(Deserialize, Clone)]
struct RvFrame {
    time: i64,
    path: String,
}

#[derive(Deserialize)]
struct RvRadar {
    #[serde(default)]
    past: Vec<RvFrame>,
    #[serde(default)]
    nowcast: Vec<RvFrame>,
}

#[derive(Deserialize)]
struct RvIndex {
    host: String,
    radar: RvRadar,
}

/// RainViewer の雨雲タイル PNG を取得して RgbaImage にする。
/// 失敗時は呼び出し側で None 扱いにして、その位置の雨雲はスキップする。
///
/// HTTP 応答を PNG としてデコードし、透明度を保持した RGBA 画像を返す。
async fn fetch_radar_tile(client: &reqwest::Client, url: &str) -> Result<Arc<image::RgbaImage>> {
    let bytes = client
        .get(url)
        .send()
        .await?
        .error_for_status()?
        .bytes()
        .await?;
    let img = decode_rainviewer_tile(&bytes)?;
    Ok(Arc::new(img))
}

fn decode_rainviewer_tile(bytes: &[u8]) -> Result<image::RgbaImage> {
    Ok(image::load_from_memory(bytes)
        .context("RainViewer タイルのデコード失敗")?
        .to_rgba8())
}

impl OpenMeteo {
    /// 表示範囲 view に掛かる RainViewer の雨雲タイルだけを並列取得する。
    ///
    /// 地図と違って radar_z は 7 固定（1タイル ~80km）なので、view (~5-20km) は
    /// 通常 radar タイル 1 枚に収まる。view が radar タイル境界を跨ぐときだけ
    /// 最大 4 枚必要になる。view の四隅から含まれるタイル範囲を計算して
    /// その範囲だけフェッチする（5x3=15 を盲目的に取ると 14 枚が無駄になる）。
    /// 結果のキーは中心タイル `center` からの相対位置。
    async fn fetch_rainviewer_tiles(
        &self,
        tile_url_base: &str,
        radar_z: u8,
        center: (u32, u32),
        view: &ViewBounds,
        user: (f64, f64),
    ) -> HashMap<TileOffset, Arc<image::RgbaImage>> {
        let (rcx, rcy) = center;
        let (lon, lat) = user;
        // color=2 (Universal Blue) は JMA に近い青系の配色
        // options="1_1" = smoothed + with snow
        let color_scheme: u8 = 2;
        let (_, rtx_w, _) = lonlat_to_tile(view.lon_w, lat, radar_z);
        let (_, rtx_e, _) = lonlat_to_tile(view.lon_e, lat, radar_z);
        let (_, _, rty_n) = lonlat_to_tile(lon, view.lat_n, radar_z);
        let (_, _, rty_s) = lonlat_to_tile(lon, view.lat_s, radar_z);
        let mut radar_fetches = Vec::new();
        for ty in rty_n..=rty_s {
            for tx in rtx_w..=rtx_e {
                let dx = tx as i32 - rcx as i32;
                let dy = ty as i32 - rcy as i32;
                let url = format!("{tile_url_base}/256/{radar_z}/{tx}/{ty}/{color_scheme}/1_1.png");
                let client = self.client.clone();
                radar_fetches.push(async move {
                    let g = match fetch_radar_tile(&client, &url).await {
                        Ok(image) => Some(image),
                        Err(error) => {
                            // URL はタイル座標から利用者の位置が分かるので含めない。
                            // 原因の切り分け用に HTTP ステータスだけを記録する。
                            let status = error
                                .downcast_ref::<reqwest::Error>()
                                .and_then(reqwest::Error::status);
                            tracing::warn!(
                                ?status,
                                dx,
                                dy,
                                "RainViewer タイル取得またはデコード失敗; tile skipped"
                            );
                            None
                        }
                    };
                    ((dx, dy), g)
                });
            }
        }
        futures::future::join_all(radar_fetches)
            .await
            .into_iter()
            .filter_map(|(offset, tile)| tile.map(|tile| (offset, tile)))
            .collect()
    }
}

/// time_offset で表示するフレームを選ぶ。
///   0  → past の最新（=現在の雨雲）
///   -N → past の N 個前
///   +N → nowcast の N-1 番目
///
/// RainViewer 無料枠は past のみで未来予測がない（nowcast = 0）ことが多いので、
/// アプリの再生ループ範囲(-6〜+12)に対してフレーム数が足りない。
/// 範囲外は端にクランプする（=再生は最新まで進んで、loop 巻き戻しで一度だけ過去に戻る）。
/// modulo 循環は途中で時間が逆走するので避ける。
fn pick_rainviewer_frame(radar: &RvRadar, time_offset: i32) -> Result<&RvFrame> {
    // past の後ろに nowcast が続く 1 本の列とみなす
    let total = (radar.past.len() + radar.nowcast.len()) as i32;
    if total == 0 {
        anyhow::bail!("RainViewer: no radar frames available");
    }
    let latest_past_idx = radar.past.len().saturating_sub(1) as i32;
    let pick_idx = (latest_past_idx + time_offset).clamp(0, total - 1) as usize;
    Ok(radar
        .past
        .iter()
        .chain(radar.nowcast.iter())
        .nth(pick_idx)
        .expect("pick_idx は 0..total にクランプ済み"))
}

/// 背景地図の上に RainViewer 雨雲タイルをアルファ合成する。
/// 地図と雨雲は別ズーム (map_z >= radar_z) の場合があるので、それぞれ別に lookup する。
fn build_composite_image_rv(
    aspect: f64,
    view: &ViewBounds,
    user: (f64, f64),
    map: TileLayer<'_, image::RgbaImage>,
    radar: TileLayer<'_, image::RgbaImage>,
) -> Option<image::DynamicImage> {
    compose_radar_image(aspect, view, user, map, radar, |tile, fx, fy, pixel| {
        // RainViewer は事前色付け済み RGBA タイル
        let pix = sample_bilinear(tile, fx, fy);
        // RainViewer のタイルはフル不透明の領域が多く、そのまま重ねると
        // 地図を完全に覆ってしまう。0.55 倍してから合成し、雨雲が
        // 地図の上に半透明で乗っているように見せる。
        let a = (pix.0[3] as f64 / 255.0) * 0.55;
        if a > 0.0 {
            pixel.0[0] = blend(pixel.0[0], pix.0[0], a);
            pixel.0[1] = blend(pixel.0[1], pix.0[1], a);
            pixel.0[2] = blend(pixel.0[2], pix.0[2], a);
        }
    })
}

#[cfg(test)]
#[path = "tests/open_meteo.rs"]
mod tests;
