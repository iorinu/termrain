use super::*;
use crate::api::radar_view::{TileLayer, ViewBounds};
use crate::api::test_support::counting_proxy_client;
use crate::api::{WeatherIcon, WeatherProvider};
use crate::config::MapStyle;
use crate::i18n::Language;

#[test]
fn maps_wmo_code_ranges_to_icons() {
    assert_eq!(wmo_to_icon(0), WeatherIcon::Sunny);
    assert_eq!(wmo_to_icon(2), WeatherIcon::PartlyCloudy);
    assert_eq!(wmo_to_icon(45), WeatherIcon::Cloudy);
    assert_eq!(wmo_to_icon(61), WeatherIcon::Rain);
    assert_eq!(wmo_to_icon(71), WeatherIcon::Snow);
    assert_eq!(wmo_to_icon(95), WeatherIcon::Thunder);
    assert_eq!(wmo_to_icon(100), WeatherIcon::Unknown);
}

#[test]
fn maps_wmo_codes_to_both_supported_languages() {
    assert_eq!(wmo_to_text(0, Language::Japanese), "快晴");
    assert_eq!(wmo_to_text(61, Language::Japanese), "雨");
    assert_eq!(wmo_to_text(95, Language::English), "Thunderstorm");
    assert_eq!(wmo_to_text(100, Language::English), "Unknown");
}

#[test]
fn deserializes_the_forecast_response_shape_used_by_the_provider() {
    let response: ForecastResponse = serde_json::from_str(
        r#"{
            "utc_offset_seconds": 7200,
            "current": {
                "time": "2026-06-08T18:00",
                "temperature_2m": 21.5,
                "relative_humidity_2m": 72,
                "weather_code": 61,
                "wind_speed_10m": 3.2,
                "wind_direction_10m": 180
            },
            "hourly": {
                "time": ["2026-06-08T18:00"],
                "temperature_2m": [21.5],
                "precipitation": [0.4],
                "precipitation_probability": [80],
                "weather_code": [61]
            },
            "daily": {
                "time": ["2026-06-08"],
                "weather_code": [61],
                "temperature_2m_max": [24.0],
                "temperature_2m_min": [18.0],
                "precipitation_probability_max": [90]
            }
        }"#,
    )
    .unwrap();

    assert_eq!(response.utc_offset_seconds, Some(7200));
    assert_eq!(response.current.unwrap().weather_code, 61);
    assert_eq!(response.hourly.unwrap().precipitation, vec![0.4]);
    assert_eq!(response.daily.unwrap().temperature_2m_max, vec![Some(24.0)]);
}

fn forecast_fixture() -> ForecastResponse {
    serde_json::from_str(
        r#"{
            "utc_offset_seconds": 7200,
            "current": {
                "time": "2026-06-08T18:00",
                "temperature_2m": 21.5,
                "relative_humidity_2m": 72,
                "weather_code": 61,
                "wind_speed_10m": 3.2,
                "wind_direction_10m": 180
            },
            "hourly": {
                "time": ["2026-06-08T18:00"],
                "temperature_2m": [21.5],
                "precipitation": [0.4],
                "precipitation_probability": [80],
                "weather_code": [61]
            },
            "daily": {
                "time": ["2026-06-08"],
                "weather_code": [61],
                "temperature_2m_max": [24.0],
                "temperature_2m_min": [18.0],
                "precipitation_probability_max": [90]
            }
        }"#,
    )
    .unwrap()
}

#[test]
fn converts_forecast_fixture_into_ui_weather_models() {
    let current = convert_current_weather(forecast_fixture(), Language::English).unwrap();
    let hourly = convert_hourly(forecast_fixture()).unwrap();
    let daily = convert_daily(forecast_fixture(), Language::Japanese).unwrap();

    assert_eq!(current.condition, "Rain");
    assert_eq!(current.icon, WeatherIcon::Rain);
    assert_eq!(current.temperature_c, 21.5);
    assert_eq!(current.humidity_pct, Some(72.0));
    assert_eq!(current.wind_speed_ms, Some(3.2));
    assert_eq!(current.wind_direction_deg, Some(180.0));
    assert_eq!(current.observed_at.timestamp(), 1780934400);

    assert_eq!(hourly.len(), 1);
    assert_eq!(hourly[0].temperature_c, 21.5);
    assert_eq!(hourly[0].precipitation_mm, 0.4);
    assert_eq!(hourly[0].precipitation_prob_pct, Some(80.0));
    assert_eq!(hourly[0].icon, WeatherIcon::Rain);

    assert_eq!(daily.len(), 1);
    assert_eq!(daily[0].condition, "雨");
    assert_eq!(daily[0].icon, WeatherIcon::Rain);
    assert_eq!(daily[0].temp_max_c, Some(24.0));
    assert_eq!(daily[0].temp_min_c, Some(18.0));
    assert_eq!(daily[0].precipitation_prob_pct, Some(90.0));
}

#[test]
fn converts_local_api_time_using_the_provider_offset() {
    let actual = parse_local_with_offset("2026-06-08T18:00", Some(7200)).unwrap();
    let expected = chrono::DateTime::parse_from_rfc3339("2026-06-08T16:00:00+00:00")
        .unwrap()
        .timestamp();

    assert_eq!(actual.timestamp(), expected);
    assert!(parse_local_with_offset("invalid", Some(7200)).is_err());
}

#[test]
fn falls_back_to_openfreemap_for_non_japanese_gsi_styles() {
    let provider = OpenMeteo::new();
    provider.set_map_style(MapStyle::GsiStd);
    assert_eq!(*provider.map_style.lock().unwrap(), MapStyle::OpenFreeMap);

    provider.set_map_style(MapStyle::GsiPhoto);
    assert_eq!(*provider.map_style.lock().unwrap(), MapStyle::OpenFreeMap);

    provider.set_map_style(MapStyle::OpenStreetMap);
    assert_eq!(*provider.map_style.lock().unwrap(), MapStyle::OpenStreetMap);

    provider.set_map_style(MapStyle::CartoVoyager);
    assert_eq!(*provider.map_style.lock().unwrap(), MapStyle::CartoVoyager);

    provider.set_map_style(MapStyle::OpenFreeMap);
    assert_eq!(*provider.map_style.lock().unwrap(), MapStyle::OpenFreeMap);
}

#[test]
fn stores_the_optional_carto_api_key_on_the_provider() {
    let provider = OpenMeteo::new();
    assert!(provider.carto_api_key.lock().unwrap().is_none());

    provider.set_carto_api_key(Some("test-key".into()));

    assert_eq!(
        provider.carto_api_key.lock().unwrap().as_deref(),
        Some("test-key")
    );
}

#[tokio::test]
async fn refuses_carto_radar_without_an_api_key_before_network_access() {
    let provider = OpenMeteo::new();
    provider.set_map_style(MapStyle::CartoVoyager);

    let error = provider
        .radar(48.8566, 2.3522, 7, 0, 1.0)
        .await
        .unwrap_err();

    assert_eq!(
        error.to_string(),
        "CARTO Voyager requires an API key. Check [radar].carto_api_key in the configuration file."
    );
}

#[tokio::test]
async fn refuses_carto_radar_without_opening_a_network_connection() {
    let (client, request_count, server_thread) = counting_proxy_client();
    let provider = OpenMeteo::from_client(client);
    provider.set_map_style(MapStyle::CartoVoyager);

    let error = provider
        .radar(48.8566, 2.3522, 7, 0, 1.0)
        .await
        .unwrap_err();
    server_thread.join().unwrap();

    assert_eq!(
        error.to_string(),
        "CARTO Voyager requires an API key. Check [radar].carto_api_key in the configuration file."
    );
    assert_eq!(request_count.load(std::sync::atomic::Ordering::SeqCst), 0);
}

#[test]
fn exposes_the_rainviewer_supported_offset_range() {
    assert_eq!(OpenMeteo::new().radar_offset_range(), (-12, 0));
}

#[test]
fn caps_every_possible_rainviewer_zoom_value() {
    // 上限以下はそのまま、上限を超えるズームは上限に丸める
    assert_eq!(rainviewer_zoom(0), 0);
    assert_eq!(rainviewer_zoom(5), 5);
    assert_eq!(rainviewer_zoom(7), 7);
    assert_eq!(rainviewer_zoom(8), 7);
    assert_eq!(rainviewer_zoom(13), 7);
    for zoom in u8::MIN..=u8::MAX {
        assert!(rainviewer_zoom(zoom) <= RAINVIEWER_MAX_ZOOM);
    }
}

#[test]
fn decodes_small_sparse_png_and_preserves_semitransparent_rgba() {
    let mut image = image::RgbaImage::from_pixel(256, 256, image::Rgba([0, 0, 0, 0]));
    let expected = image::Rgba([20, 80, 160, 127]);
    image.put_pixel(128, 128, expected);
    let mut encoded = std::io::Cursor::new(Vec::new());
    image::DynamicImage::ImageRgba8(image)
        .write_to(&mut encoded, image::ImageFormat::Png)
        .unwrap();
    assert!(encoded.get_ref().len() < 2000);
    let decoded = decode_rainviewer_tile(encoded.get_ref()).unwrap();
    assert_eq!(decoded.dimensions(), (256, 256));
    assert_eq!(decoded.get_pixel(128, 128), &expected);
}

#[test]
fn corrupt_rainviewer_image_cannot_be_decoded() {
    assert!(decode_rainviewer_tile(b"not a png").is_err());
}

#[test]
fn composite_image_has_expected_size_and_user_marker() {
    let image = build_composite_image_rv(
        1.0,
        &ViewBounds {
            lon_w: -45.0,
            lon_e: 45.0,
            lat_s: -45.0,
            lat_n: 45.0,
        },
        (0.0, 0.0),
        TileLayer {
            z: 1,
            cx: 1,
            cy: 1,
            tiles: &std::collections::HashMap::new(),
        },
        TileLayer {
            z: 1,
            cx: 1,
            cy: 1,
            tiles: &std::collections::HashMap::new(),
        },
    )
    .unwrap()
    .to_rgba8();

    assert_eq!(image.dimensions(), (1024, 1024));
    assert_eq!(image.get_pixel(512, 512), &image::Rgba([255, 220, 0, 255]));
}

#[test]
fn composites_a_semitransparent_radar_tile_over_a_map_tile() {
    let mut map_images = std::collections::HashMap::new();
    map_images.insert(
        (0, 0),
        Arc::new(image::RgbaImage::from_pixel(
            256,
            256,
            image::Rgba([255, 255, 255, 255]),
        )),
    );
    let mut radar_images = std::collections::HashMap::new();
    radar_images.insert(
        (0, 0),
        Arc::new(image::RgbaImage::from_pixel(
            256,
            256,
            image::Rgba([255, 0, 0, 255]),
        )),
    );

    let image = build_composite_image_rv(
        1.0,
        &ViewBounds {
            lon_w: -90.0,
            lon_e: 90.0,
            lat_s: -45.0,
            lat_n: 45.0,
        },
        (0.0, 0.0),
        TileLayer {
            z: 0,
            cx: 0,
            cy: 0,
            tiles: &map_images,
        },
        TileLayer {
            z: 0,
            cx: 0,
            cy: 0,
            tiles: &radar_images,
        },
    )
    .unwrap()
    .to_rgba8();

    assert_eq!(
        image.get_pixel(100, 100),
        &image::Rgba([255, 114, 114, 255])
    );
}

#[test]
fn picks_rainviewer_frames_relative_to_the_latest_past_frame() {
    let frame = |time: i64| RvFrame {
        time,
        path: format!("/{time}"),
    };
    let radar = RvRadar {
        past: vec![frame(1), frame(2), frame(3)],
        nowcast: vec![frame(4)],
    };
    let pick = |offset| pick_rainviewer_frame(&radar, offset).unwrap().time;
    assert_eq!(pick(0), 3);
    assert_eq!(pick(-1), 2);
    assert_eq!(pick(1), 4);
    // 範囲外は両端にクランプ（循環しない）
    assert_eq!(pick(-10), 1);
    assert_eq!(pick(10), 4);

    let empty = RvRadar {
        past: Vec::new(),
        nowcast: Vec::new(),
    };
    assert!(pick_rainviewer_frame(&empty, 0).is_err());
}
