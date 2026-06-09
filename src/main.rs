use std::collections::HashMap;
use std::error::Error;
use tiny_skia::{Color, Paint, PathBuilder, Pixmap, Rect, Stroke, Transform};
use x11rb::connection::{Connection, RequestConnection};
use x11rb::protocol::shm::{ConnectionExt as _, Seg};
use x11rb::protocol::xproto::{
    ConnectionExt as _, CreateGCAux, CreateWindowAux, EventMask, ImageFormat, WindowClass,
};
use x11rb::protocol::Event;
use x11rb::rust_connection::RustConnection;

// --- 1. Domain Data & State Definition ---
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Timeframe {
    Daily,
    Hourly,
    FiveMinute,
}

#[derive(Debug, Clone)]
pub struct MarketKline {
    pub open: f32,
    pub high: f32,
    pub low: f32,
    pub close: f32,
    pub volume: f32,
}

impl MarketKline {
    /// Semigroup associative binary operation for contiguous time-series aggregation.
    pub fn combine(self, next: Self) -> Self {
        Self {
            open: self.open,
            high: self.high.max(next.high),
            low: self.low.min(next.low),
            close: next.close,
            volume: self.volume + next.volume,
        }
    }
}

// --- 2. Semantic AST Scene Graph Primitives ---
#[derive(Debug, Clone)]
pub enum ChartPrimitive {
    VolumeProfileBar {
        right_x: f32,
        y_top: f32,
        y_bottom: f32,
        width: f32,
        color: Color,
    },
    Candlestick {
        center_x: f32,
        open: f32,
        high: f32,
        low: f32,
        close: f32,
    },
    VolumeBar {
        x: f32,
        width: f32,
        y_base: f32,
        y_top: f32,
        color: Color,
    },
}

// --- 3. Pure Projection Mapping Functors ---

pub fn project_volume_profile(
    raw_data: &[MarketKline],
    width: f32,
    height: f32,
    min_price: f32,
    max_price: f32,
    padding: f32,
    right_margin_x: f32,
) -> Vec<ChartPrimitive> {
    if raw_data.is_empty() || max_price == min_price {
        return Vec::new();
    }

    let price_range = max_price - min_price;
    let plot_height = height - (padding * 2.0);
    let plot_width = width - (padding * 2.0);
    
    let raw_bucket_size = price_range / 60.0;
    let step_sizes = [10.0, 25.0, 50.0, 100.0, 250.0, 500.0, 1000.0, 2500.0];
    let bucket_size = step_sizes
        .iter()
        .copied()
        .min_by(|&a, &b| (a - raw_bucket_size).abs().partial_cmp(&(b - raw_bucket_size).abs()).unwrap())
        .unwrap_or(100.0);

    let mut buckets: HashMap<i64, f32> = HashMap::new();

    let mut add_vol = |p_min: f32, p_max: f32, vol: f32| {
        if vol <= 0.0 { return; }
        if p_max <= p_min {
            let idx = (p_min / bucket_size).floor() as i64;
            *buckets.entry(idx).or_insert(0.0) += vol;
            return;
        }
        let start_idx = (p_min / bucket_size).floor() as i64;
        let end_idx = (p_max / bucket_size).floor() as i64;
        let range = p_max - p_min;

        for idx in start_idx..=end_idx {
            let b_min = (idx as f32) * bucket_size;
            let b_max = b_min + bucket_size;
            let overlap = b_max.min(p_max) - b_min.max(p_min);
            if overlap > 0.0 {
                *buckets.entry(idx).or_insert(0.0) += vol * (overlap / range);
            }
        }
    };

    for k in raw_data {
        let b_high = k.open.max(k.close);
        let b_low = k.open.min(k.close);
        let body_range = b_high - b_low;
        let upper_range = k.high - b_high;
        let lower_range = b_low - k.low;
        let wick_range = upper_range + lower_range;

        let (body_vol, wick_vol) = if body_range == 0.0 {
            (0.0, k.volume)
        } else if wick_range == 0.0 {
            (k.volume, 0.0)
        } else {
            (k.volume * 0.70, k.volume * 0.30)
        };

        add_vol(b_low, b_high, body_vol);
        if wick_range > 0.0 {
            add_vol(b_high, k.high, wick_vol * (upper_range / wick_range));
            add_vol(k.low, b_low, wick_vol * (lower_range / wick_range));
        }
    }

    let max_bucket_vol = buckets.values().copied().fold(0.0_f32, f32::max);
    let map_y = |price: f32| height - padding - ((price - min_price) / price_range * plot_height);
    let max_bar_width = plot_width * 0.40; 

    buckets.into_iter()
        .filter(|&(_, vol)| vol > 0.0)
        .map(|(idx, vol)| {
            let b_min = (idx as f32) * bucket_size;
            let b_max = b_min + bucket_size;
            ChartPrimitive::VolumeProfileBar {
                right_x: right_margin_x,
                y_top: map_y(b_max),
                y_bottom: map_y(b_min),
                width: (vol / max_bucket_vol) * max_bar_width,
                color: Color::from_rgba8(54, 116, 217, 85), 
            }
        })
        .collect()
}

pub fn project_candlesticks(
    candles: &[MarketKline],
    width: f32,
    height: f32,
    padding: f32,
    min_low: f32,
    max_high: f32,
) -> Vec<ChartPrimitive> {
    if candles.is_empty() { return Vec::new(); }

    let max_vol = candles.iter().map(|k| k.volume).fold(f32::NEG_INFINITY, f32::max);
    let price_range = if max_high == min_low { 1.0 } else { max_high - min_low };
    let plot_height = height - (padding * 2.0);
    let plot_width = width - (padding * 2.0);
    let stride = plot_width / candles.len() as f32;

    candles.iter().enumerate().flat_map(|(i, kline)| {
        let center_x = padding + (i as f32 * stride);
        let map_y = |price: f32| height - padding - ((price - min_low) / price_range * plot_height);

        let vol_height = if max_vol > 0.0 { (kline.volume / max_vol) * (plot_height * 0.12) } else { 0.0 };
        let y_base = height - padding;
        let is_bullish = kline.close >= kline.open;

        vec![
            ChartPrimitive::VolumeBar {
                x: (center_x - (stride * 0.35)).round(),
                width: (stride * 0.70).max(1.0).round(),
                y_base,
                y_top: y_base - vol_height,
                color: if is_bullish { Color::from_rgba8(38, 166, 154, 30) } else { Color::from_rgba8(239, 83, 80, 30) },
            },
            ChartPrimitive::Candlestick {
                center_x, 
                open: map_y(kline.open), 
                high: map_y(kline.high), 
                low: map_y(kline.low), 
                close: map_y(kline.close),
            }
        ]
    }).collect()
}

// --- 4. Pixel-Perfect Rasterization Engine ---
pub fn render_primitive(primitive: &ChartPrimitive, pixmap: &mut Pixmap, stride_width: f32) {
    match primitive {
        ChartPrimitive::VolumeProfileBar { right_x, y_top, y_bottom, width, color } => {
            let mut paint = Paint::default();
            paint.set_color(*color);
            paint.anti_alias = false;
            let height = (y_bottom - y_top).abs().max(1.0);
            if *width > 0.0 {
                let render_height = if height > 2.0 { height - 1.0 } else { height };
                if let Some(rect) = Rect::from_xywh(*right_x - *width, *y_top, *width, render_height) {
                    pixmap.fill_rect(rect, &paint, Transform::identity(), None);
                }
            }
        }
        ChartPrimitive::Candlestick { center_x, open, high, low, close } => {
            let is_bullish = close <= open;
            let color = if is_bullish { Color::from_rgba8(38, 166, 154, 255) } else { Color::from_rgba8(239, 83, 80, 255) };
            let mut paint = Paint::default();
            paint.set_color(color);
            paint.anti_alias = false;

            let snapped_x = center_x.round();
            let mut wick_pb = PathBuilder::new();
            wick_pb.move_to(snapped_x, *high);
            wick_pb.line_to(snapped_x, *low);
            if let Some(path) = wick_pb.finish() {
                pixmap.stroke_path(&path, &paint, &Stroke::default(), Transform::identity(), None);
            }

            let body_width = (stride_width * 0.70).max(1.0).round();
            let body_top = open.min(*close);
            let body_height = (open - close).abs().max(1.0);
            if let Some(rect) = Rect::from_xywh(snapped_x - (body_width / 2.0), body_top, body_width, body_height) {
                pixmap.fill_rect(rect, &paint, Transform::identity(), None);
            }
        }
        ChartPrimitive::VolumeBar { x, width, y_base, y_top, color } => {
            let mut paint = Paint::default();
            paint.set_color(*color);
            paint.anti_alias = false;
            let height = (y_base - y_top).abs();
            if height > 0.0 {
                if let Some(rect) = Rect::from_xywh(*x, *y_top, *width, height) {
                    pixmap.fill_rect(rect, &paint, Transform::identity(), None);
                }
            }
        }
    }
}

// --- 5. Pure JSON Network Parser Endpoint ---
fn fetch_binance_klines(symbol: &str, interval: &str, limit: usize) -> Result<Vec<MarketKline>, Box<dyn Error>> {
    let url = format!("https://api.binance.com/api/v3/klines?symbol={}&interval={}&limit={}", symbol, interval, limit);
    let response: Vec<Vec<serde_json::Value>> = ureq::get(&url).call()?.into_json()?;
    
    Ok(response.into_iter().filter(|item| item.len() >= 6).map(|item| MarketKline { 
        open: item[1].as_str().unwrap_or("0").parse().unwrap_or(0.0),
        high: item[2].as_str().unwrap_or("0").parse().unwrap_or(0.0),
        low: item[3].as_str().unwrap_or("0").parse().unwrap_or(0.0),
        close: item[4].as_str().unwrap_or("0").parse().unwrap_or(0.0),
        volume: item[5].as_str().unwrap_or("0").parse().unwrap_or(0.0),
    }).collect())
}

// --- 6. Unified Representation Aggregator / State Machine Pipeline ---
fn load_and_render_scene(timeframe: Timeframe, w: f32, h: f32, pixmap: &mut Pixmap) -> Result<f32, Box<dyn Error>> {
    pixmap.fill(Color::from_rgba8(26, 27, 38, 255));
    
    let (raw_data, visible_candles) = match timeframe {
        Timeframe::Daily => {
            println!("Loading Triple Screen [1/3]: 100 Daily Macro Candles...");
            let data = fetch_binance_klines("BTCUSDT", "1d", 100)?;
            (data.clone(), data) // Identity transformations
        }
        Timeframe::Hourly => {
            println!("Loading Triple Screen [2/3]: 100 Hourly Intermediate Candles...");
            let data = fetch_binance_klines("BTCUSDT", "1h", 100)?;
            (data.clone(), data) // Identity transformations
        }
        Timeframe::FiveMinute => {
            println!("Loading Triple Screen [3/3]: 100 Micro 5m Candles (folded from 500m)...");
            let raw_1m = fetch_binance_klines("BTCUSDT", "1m", 500)?;
            let folded_m5: Vec<MarketKline> = raw_1m
                .chunks(5)
                .filter_map(|chunk| chunk.iter().cloned().reduce(|acc, k| acc.combine(k)))
                .collect();
            (raw_1m, folded_m5)
        }
    };

    let min_low = raw_data.iter().map(|k| k.low).fold(f32::INFINITY, f32::min);
    let max_high = raw_data.iter().map(|k| k.high).fold(f32::NEG_INFINITY, f32::max);

    let mut scene = project_volume_profile(&raw_data, w, h, min_low, max_high, 50.0, w - 50.0);
    scene.extend(project_candlesticks(&visible_candles, w, h, 50.0, min_low, max_high));

    let plot_width = w - 100.0;
    let stride_width = plot_width / visible_candles.len() as f32;

    for primitive in &scene {
        render_primitive(primitive, pixmap, stride_width);
    }

    Ok(stride_width)
}

// --- 7. Core Infrastructure Subsystem ---
struct ShmState<'a> {
    conn: &'a RustConnection,
    seg_id: Seg,
    addr: *mut libc::c_void,
    size: usize,
}

impl<'a> ShmState<'a> {
    fn new(conn: &'a RustConnection, size: usize) -> Result<Self, Box<dyn Error>> {
        unsafe {
            let shmid = libc::shmget(libc::IPC_PRIVATE, size, libc::IPC_CREAT | 0o600);
            if shmid == -1 { return Err("shmget failed".into()); }
            let addr = libc::shmat(shmid, std::ptr::null(), 0);
            if addr == libc::MAP_FAILED {
                libc::shmctl(shmid, libc::IPC_RMID, std::ptr::null_mut());
                return Err("shmat failed".into());
            }
            let seg_id = conn.generate_id()?;
            conn.shm_attach(seg_id, shmid as u32, false)?;
            libc::shmctl(shmid, libc::IPC_RMID, std::ptr::null_mut());
            Ok(Self { conn, seg_id, addr, size })
        }
    }
    fn data_mut(&mut self) -> &mut [u8] {
        unsafe { std::slice::from_raw_parts_mut(self.addr as *mut u8, self.size) }
    }
}

impl<'a> Drop for ShmState<'a> {
    fn drop(&mut self) {
        let _ = self.conn.shm_detach(self.seg_id);
        unsafe { libc::shmdt(self.addr); }
    }
}

fn copy_pixmap_to_shm(pixmap: &Pixmap, shm: &mut ShmState) {
    for (s, d) in pixmap.data().chunks_exact(4).zip(shm.data_mut().chunks_exact_mut(4)) {
        d[0] = s[2]; d[1] = s[1]; d[2] = s[0]; d[3] = s[3]; // RGBA to BGRA
    }
}

fn main() -> Result<(), Box<dyn Error>> {
    let (conn, screen_num) = RustConnection::connect(None)?;
    let screen = &conn.setup().roots[screen_num];

    if conn.extension_information(x11rb::protocol::shm::X11_EXTENSION_NAME)?.is_none() {
        return Err("MIT-SHM support missing".into());
    }

    let (w, h) = (1920, 1080);
    let win_id = conn.generate_id()?;
    let gc_id = conn.generate_id()?;

    conn.create_window(
        screen.root_depth, win_id, screen.root, 0, 0, w, h, 0, WindowClass::INPUT_OUTPUT,
        screen.root_visual, &CreateWindowAux::new().event_mask(EventMask::EXPOSURE | EventMask::KEY_PRESS).background_pixel(0xFF1A1B26),
    )?;
    conn.create_gc(gc_id, win_id, &CreateGCAux::new())?;
    conn.map_window(win_id)?;
    conn.flush()?;

    // Persistent SHM and tiny-skia drawing buffers initialized ONCE right at the start
    let mut shm = ShmState::new(&conn, (w as usize * h as usize * 4))?;
    let mut pixmap = Pixmap::new(w as u32, h as u32).ok_or("Pixmap allocation failure")?;
    
    // Default system boot state: Daily Macro
    let mut current_timeframe = Timeframe::Daily;
    let _ = load_and_render_scene(current_timeframe, w as f32, h as f32, &mut pixmap)?;
    copy_pixmap_to_shm(&pixmap, &mut shm);

    loop {
        let event = conn.wait_for_event()?;
        match event {
            Event::Expose(_) => {
                conn.shm_put_image(
                    win_id, gc_id, w, h, 0, 0, w, h, 0, 0,
                    screen.root_depth, u8::from(ImageFormat::Z_PIXMAP), false, shm.seg_id, 0,
                )?;
                conn.flush()?;
            }
            Event::KeyPress(e) => {
                let mut state_changed = false;
                match e.detail {
                    10 => { // Keybinding '1'
                        if current_timeframe != Timeframe::Daily {
                            current_timeframe = Timeframe::Daily;
                            state_changed = true;
                        }
                    }
                    11 => { // Keybinding '2'
                        if current_timeframe != Timeframe::Hourly {
                            current_timeframe = Timeframe::Hourly;
                            state_changed = true;
                        }
                    }
                    12 => { // Keybinding '3'
                        if current_timeframe != Timeframe::FiveMinute {
                            current_timeframe = Timeframe::FiveMinute;
                            state_changed = true;
                        }
                    }
                    9 | 24 => break, // Escape or Q to terminate
                    _ => {}
                }

                if state_changed {
                    if let Err(err) = load_and_render_scene(current_timeframe, w as f32, h as f32, &mut pixmap) {
                        eprintln!("Error pulling network update: {:?}", err);
                    } else {
                        copy_pixmap_to_shm(&pixmap, &mut shm);
                        // Force structural refresh across window hierarchies
                        conn.shm_put_image(
                            win_id, gc_id, w, h, 0, 0, w, h, 0, 0,
                            screen.root_depth, u8::from(ImageFormat::Z_PIXMAP), false, shm.seg_id, 0,
                        )?;
                        conn.flush()?;
                    }
                }
            }
            _ => {}
        }
    }
    
    Ok(())
}
