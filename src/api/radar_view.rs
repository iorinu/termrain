// レーダー表示範囲とタイル合成の共通部品
//
// JMA（気象庁ナウキャスト）と Open-Meteo（RainViewer）の radar() は、
// 「表示範囲を決める → 周囲のタイルを並列取得 → 1 枚の画像に合成」という
// 同じ流れをたどる。違うのは雨雲タイルの取り方と重ね方だけなので、
// 共通部分をここにまとめ、各プロバイダは差分だけを書く。

use std::collections::HashMap;
use std::future::Future;
use std::ops::RangeInclusive;
use std::sync::{Arc, Mutex};

use image::Rgba;

use super::jma::{draw_cross, draw_legend_bar, lonlat_to_tile, tile_to_lonlat};

/// 中心タイルからの相対位置 (dx, dy)
pub(crate) type TileOffset = (i32, i32);

/// 取得・合成するタイルの範囲（中心からの相対位置）。
/// 横長の表示に対応するため、横は ±2、縦は ±1 の 5x3 枚。
pub(crate) const TILE_DX: RangeInclusive<i32> = -2..=2;
pub(crate) const TILE_DY: RangeInclusive<i32> = -1..=1;

/// 画像の横/縦比の許容範囲。横方向のタイル取得範囲 (TILE_DX) が ±2 固定なので、
/// 表示範囲がタイルからはみ出さない範囲に抑える。
pub(crate) fn clamp_aspect(aspect: f64) -> f64 {
    aspect.clamp(1.0, 2.4)
}

/// 表示範囲（地理座標）。
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) struct ViewBounds {
    pub lon_w: f64,
    pub lon_e: f64,
    pub lat_s: f64,
    pub lat_n: f64,
}

impl ViewBounds {
    /// ユーザー位置を中心に、地図ズーム `map_z` のタイル 1 枚分の範囲を作る。
    /// 横方向だけ `aspect` 倍に広げる（縦はタイル 1 枚分のまま）。
    /// map_z を上げれば範囲が自動的に狭くなる＝ズーム表示になる。
    pub(crate) fn around(lat: f64, lon: f64, map_z: u8, aspect: f64) -> Self {
        let (_, cx, cy) = lonlat_to_tile(lon, lat, map_z);
        let (lat_n_c, lon_w_c) = tile_to_lonlat(map_z, cx, cy);
        let (lat_s_c, lon_e_c) = tile_to_lonlat(map_z, cx + 1, cy + 1);
        let half_lon = (lon_e_c - lon_w_c) / 2.0 * aspect;
        let half_lat = (lat_n_c - lat_s_c) / 2.0;
        Self {
            lon_w: lon - half_lon,
            lon_e: lon + half_lon,
            lat_s: lat - half_lat,
            lat_n: lat + half_lat,
        }
    }

    /// RadarGrid.bounds 形式 ((南, 西), (北, 東)) に変換する。
    pub(crate) fn as_grid_bounds(&self) -> ((f64, f64), (f64, f64)) {
        ((self.lat_s, self.lon_w), (self.lat_n, self.lon_e))
    }

    /// 表示範囲を width x height に分割したときの、(i, j) 番目のマスの中心の (lon, lat)。
    /// j=0 が北端（画像の上）。
    pub(crate) fn cell_center(&self, i: u32, j: u32, width: u32, height: u32) -> (f64, f64) {
        let lon = self.lon_w + (self.lon_e - self.lon_w) * (i as f64 + 0.5) / width as f64;
        let lat = self.lat_n - (self.lat_n - self.lat_s) * (j as f64 + 0.5) / height as f64;
        (lon, lat)
    }
}

/// あるズームで取得したタイル群。
/// `tiles` のキーは中心タイル (cx, cy) からの相対位置。
pub(crate) struct TileLayer<'a, T> {
    pub z: u8,
    pub cx: u32,
    pub cy: u32,
    pub tiles: &'a HashMap<TileOffset, Arc<T>>,
}

// derive(Clone, Copy) だと T にも Copy を要求してしまうので手書きする。
// 中身は数値と参照だけなのでコピーしても安い。
impl<T> Clone for TileLayer<'_, T> {
    fn clone(&self) -> Self {
        *self
    }
}
impl<T> Copy for TileLayer<'_, T> {}

impl<'a, T> TileLayer<'a, T> {
    /// (lon, lat) を含むタイルと、そのタイル内の相対位置 (fx, fy) (0.0〜1.0、左上が原点) を返す。
    /// 取得範囲外、または取得に失敗したタイルなら None。
    pub(crate) fn locate(&self, lon: f64, lat: f64) -> Option<(&'a T, f64, f64)> {
        let (_, tx, ty) = lonlat_to_tile(lon, lat, self.z);
        let dx = tx as i32 - self.cx as i32;
        let dy = ty as i32 - self.cy as i32;
        if !TILE_DX.contains(&dx) || !TILE_DY.contains(&dy) {
            return None;
        }
        let tile = self.tiles.get(&(dx, dy))?;
        let (lat_n_t, lon_w_t) = tile_to_lonlat(self.z, tx, ty);
        let (lat_s_t, lon_e_t) = tile_to_lonlat(self.z, tx + 1, ty + 1);
        let fx = (lon - lon_w_t) / (lon_e_t - lon_w_t);
        let fy = (lat_n_t - lat) / (lat_n_t - lat_s_t);
        Some((tile.as_ref(), fx, fy))
    }
}

/// 中心タイル (cx, cy) の周囲 5x3 枚を並列に取得する。
///
/// `fetch(tx, ty)` は 1 枚分を取得する非同期処理で、失敗時は None を返す。
/// 座標が負になるタイル（地図の端の外）は取得しない。
/// 結果は中心からの相対位置 (dx, dy) をキーにした HashMap。失敗したタイルは含まない。
pub(crate) async fn fetch_tiles_around<T, F, Fut>(
    cx: u32,
    cy: u32,
    fetch: F,
) -> HashMap<TileOffset, Arc<T>>
where
    F: Fn(u32, u32) -> Fut,
    Fut: Future<Output = Option<Arc<T>>>,
{
    let mut fetches = Vec::with_capacity(15);
    for dy in TILE_DY {
        for dx in TILE_DX {
            let tx = cx as i32 + dx;
            let ty = cy as i32 + dy;
            if tx < 0 || ty < 0 {
                continue;
            }
            let fut = fetch(tx as u32, ty as u32);
            fetches.push(async move { ((dx, dy), fut.await) });
        }
    }
    futures::future::join_all(fetches)
        .await
        .into_iter()
        // Option を filter_map で外して、成功したタイルだけ残す
        .filter_map(|(offset, tile)| tile.map(|tile| (offset, tile)))
        .collect()
}

/// 背景地図タイルの取得結果を Option にする。失敗はログに残して None（そのタイルは白地になる）。
pub(crate) fn map_tile_or_warn<T>(
    result: anyhow::Result<T>,
    style: &Mutex<crate::config::MapStyle>,
    z: u8,
    x: u32,
    y: u32,
) -> Option<T> {
    match result {
        Ok(tile) => Some(tile),
        Err(error) => {
            tracing::warn!(
                "背景地図タイル取得失敗 style={:?} z={} x={} y={}: {error:#}",
                *style.lock().unwrap(),
                z,
                x,
                y
            );
            None
        }
    }
}

/// 地図タイルと雨雲タイルを、表示範囲 `view` で 1 枚の画像に合成する。
///
/// 出力の各ピクセルについて「地理座標 → どのタイルのどの位置か」を逆引きして色を拾う。
/// 地図の色を下地にして、`overlay_rain(雨雲タイル, fx, fy, 下地の色)` で雨雲を重ねる
/// （重ね方はプロバイダごとに違うので関数として受け取る）。
/// 最後にユーザー位置の黄色い十字と、下端の凡例カラーバーを描き込む。
pub(crate) fn compose_radar_image(
    aspect: f64,
    view: &ViewBounds,
    user: (f64, f64),
    map: TileLayer<'_, image::RgbaImage>,
    rain: TileLayer<'_, image::RgbaImage>,
    overlay_rain: impl Fn(&image::RgbaImage, f64, f64, &mut Rgba<u8>),
) -> Option<image::DynamicImage> {
    // 出力解像度。view の地理的な縦横比（≒aspect）とピクセル比を一致させないと
    // 画像が縦/横に潰れて見える。
    // 表示パネルの幅をレイアウト側で「画像のアスペクト比に合わせる」ことで歪み回避。
    let out_h: u32 = 1024;
    let out_w: u32 = ((out_h as f64 * aspect).round() as u32).clamp(1024, 2560);
    let mut canvas = image::RgbaImage::from_pixel(out_w, out_h, Rgba([255, 255, 255, 255]));

    for j in 0..out_h {
        for i in 0..out_w {
            let (v_lon, v_lat) = view.cell_center(i, j, out_w, out_h);
            // 地図（無ければ白）
            let mut pixel = match map.locate(v_lon, v_lat) {
                Some((tile, fx, fy)) => super::jma::sample_bilinear(tile, fx, fy),
                None => Rgba([255, 255, 255, 255]),
            };
            // 雨雲
            if let Some((tile, fx, fy)) = rain.locate(v_lon, v_lat) {
                overlay_rain(tile, fx, fy, &mut pixel);
            }
            canvas.put_pixel(i, j, pixel);
        }
    }

    // ユーザー位置に黄色の十字を描き込む
    let (user_lon, user_lat) = user;
    let user_px = ((user_lon - view.lon_w) / (view.lon_e - view.lon_w) * out_w as f64) as i32;
    let user_py = ((view.lat_n - user_lat) / (view.lat_n - view.lat_s) * out_h as f64) as i32;
    draw_cross(&mut canvas, user_px, user_py, 12, Rgba([255, 220, 0, 255]));

    // 凡例カラーバーを下端に焼き込む
    draw_legend_bar(&mut canvas);

    Some(image::DynamicImage::ImageRgba8(canvas))
}
