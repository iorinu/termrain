// 雨雲レーダーパネル
//
// 描画方法は 2 通り:
//   - 画像版:   Kitty/Sixel 等の画像プロトコルが使えるとき、API 側で合成した画像をそのまま出す
//   - Braille版: 画像が使えない端末向け。Canvas に点と線で地図と雨雲を描く
//
// Braille版の表示レイヤ（下から順）:
//   0. 背景地図ドット（地理院淡色タイル由来）
//   1. 市町村界 → 都道府県境 → 海岸線（後ろほど明るい）
//   2. 雨雲降水セル（色付き Braille 点）
//   3. 主要都市マーカー / 現在地 "+" / 「降水なし」
//   4. 方位 (N/S/E/W)・凡例・スケール/座標ラベル・出典
//
// ratatui::widgets::canvas::Canvas は内部で Braille 文字（⠿）を使って
// 「1セル=2x4ドット」の点描画ができる。地図線も雨雲点も同じキャンバスに
// 重ねて描画することで、雨雲レーダー風の見た目になる。
//
// 座標変換:
//   レーダー grid は (width, height) のセル空間。bounds = ((lat_s, lon_w), (lat_n, lon_e))。
//   海岸線データは (lon, lat) の地理座標。
//   両者を共通の「キャンバス座標 (x, y) = (0..width, 0..height)」に変換する。
//     x = (lon - lon_w) / (lon_e - lon_w) * width
//     y = (lat - lat_s) / (lat_n - lat_s) * height   // 北が上

use ratatui::Frame;
use ratatui::layout::Rect;
use ratatui::style::{Color, Modifier, Style};
use ratatui::symbols;
use ratatui::text::{Line, Span};
use ratatui::widgets::{
    Block, BorderType, Borders, Paragraph, Wrap,
    canvas::{Canvas, Context, Line as CanvasLine, Points},
};

use super::titled_block;
use crate::api::RadarGrid;
use crate::app::AppState;
use crate::config::MapStyle;
use crate::i18n::Language;
use crate::map;
use crate::render::color::precipitation_color;
use ratatui_image::{Resize, StatefulImage};

const CARTO_ATTRIBUTION_HEIGHT: u16 = 3;

/// 市町村界を描くのは、表示範囲の経度幅がこれ以下のときだけ（経験的な閾値）。
/// 広い範囲で描くと線が密になりすぎて読めなくなるため。
const MUNICIPALITY_MAX_LON_SPAN: f64 = 1.5;

/// 降水量の区分 (下限, 上限, 凡例ラベル)。
/// 雨雲の点の色分けと凡例の両方をこの 1 つの表から作ることで、
/// 「凡例の色と実際の点の色がずれる」ことを防ぐ。
/// 色そのものは precipitation_color(下限) から引く。
const RAIN_BUCKETS: [(f64, f64, &str); 8] = [
    (0.1, 1.0, "1"),
    (1.0, 5.0, "5"),
    (5.0, 10.0, "10"),
    (10.0, 20.0, "20"),
    (20.0, 30.0, "30"),
    (30.0, 50.0, "50"),
    (50.0, 80.0, "80"),
    (80.0, f64::INFINITY, "80+"),
];

// レイヤごとの色
const MAP_DOT_COLOR: Color = Color::Rgb(90, 105, 125);
const MUNICIPALITY_COLOR: Color = Color::Rgb(60, 70, 85);
const PREFECTURE_COLOR: Color = Color::Rgb(100, 110, 130);
const COAST_COLOR: Color = Color::Rgb(150, 170, 200);
const CITY_COLOR: Color = Color::Rgb(120, 220, 220);
const LABEL_COLOR: Color = Color::Rgb(120, 130, 150);

/// キャンバス座標での線分 (x1, y1, x2, y2)
type Segment = (f64, f64, f64, f64);

pub fn draw(f: &mut Frame, area: Rect, state: &mut AppState) {
    // 画像レンダラー (Kitty/Sixel等) が使えて、合成画像が用意できていれば
    // そちらを優先描画する。ratatui-image なら端末ピクセル単位で滑らかな地図が出る。
    if state.radar_protocol.is_some() {
        draw_image_radar(f, area, state);
        return;
    }
    // ここから先は state を書き換えないので、共有参照 (&) として扱う
    let state: &AppState = state;
    match &state.radar {
        Some(grid) => draw_canvas_radar(f, area, state, grid),
        None => draw_empty_radar(f, area, state),
    }
}

// ===== 共通部品 =====

fn radar_map_label(style: MapStyle) -> String {
    style.label().to_string()
}

/// グリッド中の最大降水量 (mm/h)。データが無ければ 0.0。
fn max_precipitation(grid: &RadarGrid) -> f64 {
    grid.data
        .iter()
        .flat_map(|r| r.iter().copied())
        .fold(0.0_f64, f64::max)
}

fn split_radar_area(area: Rect, show_attribution: bool) -> (Rect, Option<Rect>) {
    if !show_attribution || area.height == 0 {
        return (area, None);
    }
    let attribution_height = if area.height <= CARTO_ATTRIBUTION_HEIGHT {
        1
    } else {
        CARTO_ATTRIBUTION_HEIGHT
    };
    let map_height = area.height.saturating_sub(attribution_height);
    (
        Rect::new(area.x, area.y, area.width, map_height),
        Some(Rect::new(
            area.x,
            area.y.saturating_add(map_height),
            area.width,
            attribution_height,
        )),
    )
}

/// CARTO の地図を使うときだけ、下端に出典表示用の領域を確保する。
fn split_for_attribution(area: Rect, state: &AppState) -> (Rect, Option<Rect>) {
    split_radar_area(area, state.config.radar.map_style == MapStyle::CartoVoyager)
}

/// 出典表示の領域があれば、そこに CARTO の出典を描く。
fn render_attribution_if_needed(f: &mut Frame, area: Option<Rect>, language: Language) {
    if let Some(area) = area {
        render_carto_attribution(f, area, language);
    }
}

fn render_carto_attribution(f: &mut Frame, area: Rect, language: Language) {
    let label = MapStyle::CartoVoyager.label_for_language(language);
    let attribution = if area.height == 1 {
        "© OSM contributors / © CARTO".to_string()
    } else {
        label
            .split_once('(')
            .and_then(|(_, value)| value.strip_suffix(')'))
            .unwrap_or(label)
            .replace(", ", "\n")
    };
    let paragraph = Paragraph::new(attribution)
        .style(Style::default().fg(super::theme::SUBTLE).bg(Color::Black))
        .wrap(Wrap { trim: true });
    f.render_widget(paragraph, area);
}

/// レーダーデータがまだ無い（読み込み中 or エラー）ときの表示。
fn draw_empty_radar(f: &mut Frame, area: Rect, state: &AppState) {
    let s = crate::i18n::strings(state.config.ui.language);
    // 読み込み中ならエラーが残っていても「読み込み中」を優先する
    let status = if !state.radar_loading && state.radar_error.is_some() {
        s.radar_error
    } else {
        s.loading
    };
    let block = Block::default()
        .borders(Borders::ALL)
        .border_style(Style::default().fg(Color::Gray))
        .title(Span::styled(
            format!("{} ({})", s.radar_title, status),
            Style::default()
                .fg(Color::Cyan)
                .add_modifier(Modifier::BOLD),
        ))
        .style(Style::default().bg(Color::Black));
    let inner = block.inner(area);
    f.render_widget(block, area);
    if let Some(error) = &state.radar_error {
        let paragraph = Paragraph::new(error.as_str())
            .style(Style::default().fg(super::theme::ERROR).bg(Color::Black))
            .wrap(Wrap { trim: true });
        f.render_widget(paragraph, inner);
    }
}

// ===== 画像版 =====

/// Kitty/Sixel graphics プロトコルで合成画像を描画する版。
/// StatefulImage は描画時に area サイズに合わせてリサイズするため、
/// パネルが大きいウィンドウでも画像が領域いっぱいに広がる。
fn draw_image_radar(f: &mut Frame, area: Rect, state: &mut AppState) {
    let Some(grid) = state.radar.as_ref() else {
        draw_empty_radar(f, area, state);
        return;
    };
    let title = image_radar_title(state, grid);
    let block = if state.radar_loading {
        loading_block(&title)
    } else {
        titled_block(&title)
    };
    let inner = block.inner(area);
    f.render_widget(block, area);
    let (image_area, attribution_area) = split_for_attribution(inner, state);
    if let Some(protocol) = state.radar_protocol.as_mut()
        && image_area.width > 0
        && image_area.height > 0
    {
        // Resize::Fit は「画像が area より小さければそのまま」になるので、
        // 拡大もしてほしい場合は Scale を使う。これで合成画像がパネル全域に広がる。
        let image_widget = StatefulImage::default().resize(Resize::Scale(None));
        f.render_stateful_widget(image_widget, image_area, protocol);
    }
    render_attribution_if_needed(f, attribution_area, state.config.ui.language);
}

/// 画像版のタイトル。例: "⠋ 雨雲レーダー  12:30 (+5分) ▶  max 3.0mm/h  [地図: OpenFreeMap]"
fn image_radar_title(state: &AppState, grid: &RadarGrid) -> String {
    let language = state.config.ui.language;
    let s = crate::i18n::strings(language);
    // 現在時刻との差分（分）から「+5分」等の相対表示を作る
    let diff_min = (grid.observed_at - chrono::Local::now()).num_minutes();
    let rel = relative_time_label(diff_min, language);
    let play = if state.radar_playing { " ▶" } else { "" };
    let loading_mark = if state.radar_loading {
        format!("{} ", state.spinner())
    } else {
        String::new()
    };
    let map_word = match language {
        Language::Japanese => "地図",
        Language::English => "Map",
    };
    // 数値データがない（=画像のみのプロバイダ、例: RainViewer）場合は max を表示しない
    let max_mmh = max_precipitation(grid);
    let max_part = if max_mmh > 0.0 {
        format!("  max {max_mmh:.1}mm/h")
    } else {
        String::new()
    };
    format!(
        "{}{}  {} ({}){}{}  [{}: {}]",
        loading_mark,
        s.radar_title,
        grid.observed_at.format("%H:%M"),
        rel,
        play,
        max_part,
        map_word,
        radar_map_label(state.config.radar.map_style),
    )
}

/// 現在との差（分）を「現在」「+5分」「-10min」のような表示にする。
fn relative_time_label(diff_min: i64, language: Language) -> String {
    let (now, unit) = match language {
        Language::Japanese => ("現在", "分"),
        Language::English => ("now", "min"),
    };
    if diff_min == 0 {
        now.to_string()
    } else if diff_min > 0 {
        format!("+{diff_min}{unit}")
    } else {
        // 負の数は format すると自動で "-" が付く
        format!("{diff_min}{unit}")
    }
}

/// 取得中のパネル枠。titled_block と同じ形で、枠とタイトルを WARN（黄）にして「更新中」を強調する。
fn loading_block(title: &str) -> Block<'_> {
    Block::default()
        .borders(Borders::ALL)
        .border_type(BorderType::Rounded)
        .border_style(Style::default().fg(super::theme::WARN))
        .title(Span::styled(
            format!(" {} ", title),
            Style::default()
                .fg(super::theme::WARN)
                .add_modifier(Modifier::BOLD),
        ))
        .style(Style::default().bg(super::theme::BG))
}

// ===== Braille（Canvas）版 =====

/// 画像が使えない端末向けに、Canvas 上へ地図と雨雲を描く。
fn draw_canvas_radar(f: &mut Frame, area: Rect, state: &AppState, grid: &RadarGrid) {
    let s = crate::i18n::strings(state.config.ui.language);
    let max_mmh = max_precipitation(grid);
    let title = format!(
        "{}  {}  max {:.1}mm/h  [{}]",
        s.radar_title,
        grid.observed_at.format("%m/%d %H:%M"),
        max_mmh,
        radar_map_label(state.config.radar.map_style),
    );

    // レーダーは地図表示なので、wezterm の半透明背景が透けると線も雨雲も読めない。
    // ここだけパネル全体を黒で塗ってベタ地図画面にする（titled_block の bg を上書き）。
    let block = titled_block(&title).style(Style::default().bg(Color::Black));
    let inner = block.inner(area);
    let (map_area, attribution_area) = split_for_attribution(inner, state);
    f.render_widget(block, area);

    if grid.width == 0 || grid.height == 0 {
        let p = Paragraph::new(Line::from(Span::styled(
            "データなし",
            Style::default().fg(Color::Gray),
        )));
        f.render_widget(p, map_area);
    } else if map_area.width > 0 && map_area.height > 0 {
        let scene = RadarScene::new(state, grid, max_mmh);
        let canvas = Canvas::default()
            .background_color(Color::Black)
            .marker(symbols::Marker::Braille)
            .x_bounds([0.0, scene.w])
            .y_bounds([0.0, scene.h])
            .paint(|ctx| scene.paint(ctx));
        f.render_widget(canvas, map_area);
    }
    render_attribution_if_needed(f, attribution_area, state.config.ui.language);
}

/// Canvas に描く材料一式。地理座標はすべてキャンバス座標へ投影済み。
///
/// 描画（paint）の前に投影をまとめて済ませておくことで、
/// 各レイヤの描画関数は「どこに何を置くか」だけに集中できる。
struct RadarScene<'a> {
    grid: &'a RadarGrid,
    /// キャンバスの幅・高さ（= grid のセル数）
    w: f64,
    h: f64,
    /// 表示範囲の南端・西端・北端・東端
    lat_s: f64,
    lon_w: f64,
    lat_n: f64,
    lon_e: f64,
    max_mmh: f64,
    coast: Vec<Segment>,
    prefectures: Vec<Segment>,
    /// 表示範囲が広いときは空
    municipalities: Vec<Segment>,
    /// 範囲内の主要都市 (x, y, 名前)
    cities: Vec<(f64, f64, &'static str)>,
    /// 現在地（ユーザー指定座標）
    user: (f64, f64),
}

impl<'a> RadarScene<'a> {
    fn new(state: &AppState, grid: &'a RadarGrid, max_mmh: f64) -> Self {
        let w = grid.width as f64;
        let h = grid.height as f64;
        let (lat_s, lon_w) = grid.bounds.0;
        let (lat_n, lon_e) = grid.bounds.1;
        // 0 除算を避けるため、幅が 0 の範囲でもごく小さい値にしておく
        let lon_span = (lon_e - lon_w).max(1e-9);
        let lat_span = (lat_n - lat_s).max(1e-9);

        // (lon, lat) → キャンバス (x, y)
        let project = |lon: f64, lat: f64| -> (f64, f64) {
            let x = (lon - lon_w) / lon_span * w;
            let y = (lat - lat_s) / lat_span * h; // 北が上：lat大 → y大
            (x, y)
        };
        // 地図レイヤの線分を取り出して、キャンバス座標に投影する
        let segments = |layer: map::Layer| -> Vec<Segment> {
            state
                .map
                .segments_for(layer, grid.bounds)
                .into_iter()
                .map(|(lon1, lat1, lon2, lat2)| {
                    let (x1, y1) = project(lon1, lat1);
                    let (x2, y2) = project(lon2, lat2);
                    (x1, y1, x2, y2)
                })
                .collect()
        };

        let coast = segments(map::Layer::Coast);
        let prefectures = segments(map::Layer::Prefecture);
        let municipalities = if lon_span <= MUNICIPALITY_MAX_LON_SPAN {
            segments(map::Layer::Municipality)
        } else {
            Vec::new()
        };

        let cities = map::cities()
            .iter()
            .filter(|c| c.lat >= lat_s && c.lat <= lat_n && c.lon >= lon_w && c.lon <= lon_e)
            .map(|c| {
                let (x, y) = project(c.lon, c.lat);
                (x, y, c.name)
            })
            .collect();

        // 注意: タイル中心 ≠ ユーザー位置。"+" マーカーはキャンバス中央ではなく
        // 実際の (lat, lon) を project() で変換した位置に描く必要がある。
        let user = project(
            state.config.location.longitude,
            state.config.location.latitude,
        );

        Self {
            grid,
            w,
            h,
            lat_s,
            lon_w,
            lat_n,
            lon_e,
            max_mmh,
            coast,
            prefectures,
            municipalities,
            cities,
            user,
        }
    }

    /// 全レイヤを下から順に描く。
    fn paint(&self, ctx: &mut Context<'_>) {
        // 0: 背景地図ドット（雨雲の下に置くため最初）
        paint_points(
            ctx,
            cell_centers(&self.grid.map_dots, |dot| *dot),
            MAP_DOT_COLOR,
        );
        // 1: 地図の線。暗い市町村界を一番下、明るい海岸線を一番上にする。
        //    市町村界は線が密なので暗めの色で「あるけど主張しない」程度に。
        paint_segments(ctx, &self.municipalities, MUNICIPALITY_COLOR);
        paint_segments(ctx, &self.prefectures, PREFECTURE_COLOR);
        paint_segments(ctx, &self.coast, COAST_COLOR);
        // 2: 雨雲
        paint_rain(ctx, &self.grid.data);
        // 3: マーカー類
        self.paint_markers(ctx);
        // 4: 方位・凡例・ラベル類
        paint_compass(ctx, self.w, self.h);
        paint_legend(ctx, self.w);
        self.paint_scale_labels(ctx);
    }

    /// 都市マーカー・現在地 "+"・「降水なし」
    fn paint_markers(&self, ctx: &mut Context<'_>) {
        // 都市マーカーはシアン寄りで、雨雲の青系と区別。
        // ● + 都市名 の組み合わせで地理的な参照点を提供する。
        for (cx, cy, name) in &self.cities {
            ctx.print(*cx, *cy, Span::styled("●", Style::default().fg(CITY_COLOR)));
            ctx.print(
                *cx + 1.0,
                *cy,
                Span::styled(format!(" {}", name), Style::default().fg(CITY_COLOR)),
            );
        }

        // 現在地は "+" のみ。地点名は近接する都市マーカーやヘッダーに既に出ているので付けない。
        let (user_x, user_y) = self.user;
        ctx.print(
            user_x,
            user_y,
            Span::styled(
                "+",
                Style::default()
                    .fg(Color::Yellow)
                    .add_modifier(Modifier::BOLD),
            ),
        );

        if self.max_mmh < 0.1 {
            // 「降水なし」はキャンバス中央付近に出す（現在地ラベルと被らせない）
            ctx.print(
                self.w / 2.0 - 4.0,
                self.h / 2.0 + 1.5,
                Span::styled("降水なし", Style::default().fg(Color::Gray)),
            );
        }
    }

    /// 左下のスケール・四隅の座標・地理院の出典
    fn paint_scale_labels(&self, ctx: &mut Context<'_>) {
        // 表示範囲の地理サイズ。緯度1度 ≒ 111km。
        // 経度方向は緯度によって縮むので、中央緯度の cos で補正してから km 算出。
        let mid_lat = (self.lat_s + self.lat_n) / 2.0;
        let width_km = (self.lon_e - self.lon_w) * 111.0 * mid_lat.to_radians().cos();
        let height_km = (self.lat_n - self.lat_s) * 111.0;
        let label_style = Style::default().fg(LABEL_COLOR);

        ctx.print(
            0.5,
            0.7,
            Span::styled(
                format!("≈ {:.0}km × {:.0}km", width_km, height_km),
                label_style,
            ),
        );
        ctx.print(
            0.5,
            0.0,
            Span::styled(
                format!("{:.2}°N {:.2}°E", self.lat_s, self.lon_w),
                label_style,
            ),
        );
        ctx.print(
            self.w - 14.0,
            self.h - 0.3,
            Span::styled(
                format!("{:.2}°N {:.2}°E", self.lat_n, self.lon_e),
                label_style,
            ),
        );

        // 地理院タイル利用規約に基づく出典明記
        if !self.grid.map_dots.is_empty() {
            ctx.print(
                0.5,
                -0.6,
                Span::styled(
                    "地図: 国土地理院",
                    Style::default().fg(Color::Rgb(90, 100, 120)),
                ),
            );
        }
    }
}

/// 条件を満たすセルの中心座標を、キャンバス座標の点列として返す。
///
/// grid の行 j=0 は北端（上）だが、キャンバスは y が大きいほど上なので、
/// 行番号を上下反転して y にする。
fn cell_centers<T>(rows: &[Vec<T>], keep: impl Fn(&T) -> bool) -> Vec<(f64, f64)> {
    let mut pts = Vec::new();
    for (j, row) in rows.iter().enumerate() {
        for (i, cell) in row.iter().enumerate() {
            if keep(cell) {
                let y = (rows.len() - 1 - j) as f64 + 0.5;
                let x = i as f64 + 0.5;
                pts.push((x, y));
            }
        }
    }
    pts
}

/// 点群を 1 色で描く。点が無ければ何もしない。
fn paint_points(ctx: &mut Context<'_>, pts: Vec<(f64, f64)>, color: Color) {
    if !pts.is_empty() {
        ctx.draw(&Points {
            coords: &pts,
            color,
        });
    }
}

/// 線分の集まりを 1 色で描く。
fn paint_segments(ctx: &mut Context<'_>, segments: &[Segment], color: Color) {
    for &(x1, y1, x2, y2) in segments {
        ctx.draw(&CanvasLine {
            x1,
            y1,
            x2,
            y2,
            color,
        });
    }
}

/// 雨雲を降水量の区分ごとに色分けして描く。
fn paint_rain(ctx: &mut Context<'_>, data: &[Vec<f64>]) {
    for (lo, hi, _) in RAIN_BUCKETS {
        let Some(color) = precipitation_color(lo) else {
            continue;
        };
        paint_points(ctx, cell_centers(data, |v| *v >= lo && *v < hi), color);
    }
}

/// 上下左右の中央に N/S/E/W。常に「上が北」なので、移動・ズーム後も方位感覚を保てる。
fn paint_compass(ctx: &mut Context<'_>, w: f64, h: f64) {
    let dir_style = Style::default()
        .fg(Color::Rgb(180, 180, 200))
        .add_modifier(Modifier::BOLD);
    ctx.print(w / 2.0, h - 0.5, Span::styled("N", dir_style));
    ctx.print(w / 2.0, 0.5, Span::styled("S", dir_style));
    ctx.print(0.5, h / 2.0, Span::styled("W", dir_style));
    ctx.print(w - 1.5, h / 2.0, Span::styled("E", dir_style));
}

/// 右下に降水量の凡例を縦に並べる。最下段が弱い雨、上に行くほど強い雨。
fn paint_legend(ctx: &mut Context<'_>, w: f64) {
    let legend_x = w - 8.0;
    let n = RAIN_BUCKETS.len();
    // 凡例タイトル「mm/h」
    ctx.print(
        legend_x,
        n as f64 + 0.5,
        Span::styled("mm/h", Style::default().fg(Color::Rgb(150, 160, 180))),
    );
    for (i, (lo, _, label)) in RAIN_BUCKETS.iter().enumerate() {
        let Some(color) = precipitation_color(*lo) else {
            continue;
        };
        let y = (n - 1 - i) as f64 + 0.5;
        ctx.print(legend_x, y, Span::styled("■", Style::default().fg(color)));
        ctx.print(
            legend_x + 1.0,
            y,
            Span::styled(
                format!(" {}", label),
                Style::default().fg(Color::Rgb(180, 190, 210)),
            ),
        );
    }
}

#[cfg(test)]
#[path = "tests/radar.rs"]
mod tests;
