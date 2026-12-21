use super::*;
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
fn placeholder_detection_does_not_reject_small_valid_rgba_images() {
    let mut image = image::RgbaImage::from_pixel(256, 256, image::Rgba([0, 0, 0, 0]));
    image.put_pixel(128, 128, image::Rgba([20, 80, 160, 255]));
    let mut encoded = std::io::Cursor::new(Vec::new());
    image::DynamicImage::ImageRgba8(image)
        .write_to(&mut encoded, image::ImageFormat::Png)
        .unwrap();
    assert!(encoded.get_ref().len() < 2000);
    let decoded = decode_rainviewer_tile(encoded.get_ref()).unwrap();
    assert_eq!(decoded.dimensions(), (256, 256));
    assert_eq!(
        decoded.get_pixel(128, 128),
        &image::Rgba([20, 80, 160, 255])
    );
}

#[test]
fn rgba_fingerprint_is_independent_of_png_encoding() {
    let image = image::RgbaImage::from_fn(2, 2, |x, y| image::Rgba([x as u8, y as u8, 127, 255]));
    let mut encoded = std::io::Cursor::new(Vec::new());
    image::DynamicImage::ImageRgba8(image.clone())
        .write_to(&mut encoded, image::ImageFormat::Png)
        .unwrap();
    let decoded = image::load_from_memory(encoded.get_ref())
        .unwrap()
        .to_rgba8();
    assert_eq!(rgba_fingerprint(&image), rgba_fingerprint(&decoded));
}

#[test]
fn corrupt_rainviewer_image_cannot_be_decoded() {
    assert!(decode_rainviewer_tile(b"not a png").is_err());
}

#[test]
fn recognizes_verified_rainviewer_placeholder_fixtures_after_decoding() {
    for bytes in [
        include_bytes!("fixtures/rainviewer/unsupported-zoom-z8.png").as_slice(),
        include_bytes!("fixtures/rainviewer/fully-transparent-z7.png").as_slice(),
    ] {
        assert!(decode_rainviewer_tile(bytes).is_err());
    }
}

#[test]
fn preserves_a_genuine_rainviewer_tile_and_transparency() {
    let image =
        decode_rainviewer_tile(include_bytes!("fixtures/rainviewer/paris-z7-sample.png")).unwrap();
    assert!(!is_rainviewer_placeholder(&image));
    assert!(image.pixels().any(|pixel| pixel.0[3] == 0));
    assert!(image.pixels().any(|pixel| pixel.0[3] > 0));
}

#[test]
fn placeholder_fingerprint_survives_different_png_encoding() {
    let source = image::load_from_memory(include_bytes!(
        "fixtures/rainviewer/unsupported-zoom-z8.png"
    ))
    .unwrap()
    .to_rgba8();
    let mut encoded = std::io::Cursor::new(Vec::new());
    image::DynamicImage::ImageRgba8(source.clone())
        .write_to(&mut encoded, image::ImageFormat::Png)
        .unwrap();
    let decoded = image::load_from_memory(encoded.get_ref())
        .unwrap()
        .to_rgba8();
    assert_ne!(
        encoded.get_ref().as_slice(),
        include_bytes!("fixtures/rainviewer/unsupported-zoom-z8.png")
    );
    assert!(is_rainviewer_placeholder(&decoded));
}

#[test]
fn placeholder_fingerprint_includes_image_dimensions() {
    let tile = image::load_from_memory(include_bytes!(
        "fixtures/rainviewer/fully-transparent-z7.png"
    ))
    .unwrap()
    .to_rgba8();
    let same_pixels_different_dimensions =
        image::RgbaImage::from_raw(128, 512, tile.into_raw()).unwrap();
    assert_eq!(
        rgba_fingerprint(&same_pixels_different_dimensions),
        0x9c735bed0a722325
    );
    assert!(!is_rainviewer_placeholder(
        &same_pixels_different_dimensions
    ));
}

#[test]
fn composite_image_has_expected_size_and_user_marker() {
    let image = build_composite_image_rv(
        1.0,
        1,
        1,
        1,
        1,
        1,
        1,
        -45.0,
        45.0,
        -45.0,
        45.0,
        0.0,
        0.0,
        &std::collections::HashMap::new(),
        &std::collections::HashMap::new(),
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
        0,
        0,
        0,
        0,
        0,
        0,
        -90.0,
        90.0,
        -45.0,
        45.0,
        0.0,
        0.0,
        &map_images,
        &radar_images,
    )
    .unwrap()
    .to_rgba8();

    assert_eq!(
        image.get_pixel(100, 100),
        &image::Rgba([255, 114, 114, 255])
    );
}
