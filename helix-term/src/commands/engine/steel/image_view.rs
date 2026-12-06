//! Interactive raster image viewing for Steel plugins.
//!
//! A view handle owns the decoded frames of one local image file.  Steel owns
//! the interaction state (zoom, pan, orientation, frame, inspector) and asks
//! for renders of the focused viewport; every render crops, scales and
//! composites natively on a blocking thread and produces either Kitty
//! Unicode-placeholder text (the pixels go through the backend's retained
//! upload queue) or true-colour half-block text.  Steel never sees pixels or
//! terminal escapes.

use std::{
    fs::{self, File},
    io::BufReader,
    ops::Range,
    path::{Path, PathBuf},
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc, Mutex,
    },
};

use helix_view::{
    annotations::custom_text::{CustomHighlight, CustomHighlightStyle, CustomTextAnnotations},
    graphics::Style,
};
use image::{
    codecs::{gif::GifDecoder, png::PngDecoder, webp::WebPDecoder},
    imageops::{self, FilterType},
    AnimationDecoder, DynamicImage, ImageDecoder, ImageFormat, ImageReader, Limits, Rgba,
    RgbaImage,
};
use steel::{
    rvals::{Custom, IntoSteelVal},
    steel_vm::{builtin::BuiltInModule, register_fn::RegisterFn},
    SteelErr, SteelVal,
};

use super::{
    file_snapshot::{open_canonical_regular, FileFingerprint},
    kitty_image::{
        cell_pixels, composite, encode_png_rgb, next_kitty_id, placeholder_color,
        push_placeholder_cell, terminal_color, theme_background, KITTY_DIACRITICS,
    },
    Context, CTX,
};

/// Compressed input files above this size are refused before decoding.
const MAX_FILE_BYTES: u64 = 64 * 1024 * 1024;
/// Largest accepted image edge, in pixels.
const MAX_DIMENSION: u32 = 16_384;
/// Decoded pixel budget for a still image (about 256 MiB of RGBA).
const MAX_STILL_PIXELS: u64 = 64_000_000;
/// Decoded pixel budget shared by every frame of an animation.
const MAX_ANIMATION_PIXELS: u64 = 32_000_000;
const MAX_FRAMES: usize = 1_000;
/// Frames shorter than this are clamped, matching browser behaviour for the
/// many GIFs that declare a 0 or 10 ms delay.
const MIN_FRAME_DELAY_MS: u32 = 20;
const DEFAULT_FRAME_DELAY_MS: u32 = 100;
/// Upper bound on one rendered canvas, before the terminal scales it to cells.
const MAX_CANVAS_PIXELS: f64 = 4_000_000.0;
const DECORATION_NAMESPACE: &str = "image-viewer";
const SUPPORTED_EXTENSIONS: [&str; 8] =
    ["png", "apng", "jpg", "jpeg", "jpe", "jfif", "gif", "webp"];

#[derive(Debug)]
struct Frame {
    image: Arc<RgbaImage>,
    delay_ms: u32,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Orientation {
    rotation: u16,
    flip_horizontal: bool,
    flip_vertical: bool,
}

impl Orientation {
    fn identity(&self) -> bool {
        self.rotation == 0 && !self.flip_horizontal && !self.flip_vertical
    }

    fn swaps_axes(&self) -> bool {
        self.rotation == 90 || self.rotation == 270
    }
}

/// One oriented frame plus lazily built half-resolution levels, so strongly
/// downscaled views of large photos resample from a nearby level instead of
/// the full-resolution source.
struct Oriented {
    frame: usize,
    orientation: Orientation,
    levels: Vec<Arc<RgbaImage>>,
}

struct ImageView {
    path: PathBuf,
    fingerprint: FileFingerprint,
    format: &'static str,
    frames: Vec<Frame>,
    truncated: bool,
    kitty_id: u32,
    closed: AtomicBool,
    oriented: Mutex<Option<Oriented>>,
}

impl ImageView {
    fn width(&self) -> u32 {
        self.frames[0].image.width()
    }

    fn height(&self) -> u32 {
        self.frames[0].image.height()
    }

    /// The oriented frame at the requested mip level (0 is full resolution).
    fn oriented_level(
        &self,
        frame: usize,
        orientation: Orientation,
        level: usize,
    ) -> (Arc<RgbaImage>, usize) {
        let mut cache = self.oriented.lock().unwrap();
        let hit = cache
            .as_ref()
            .is_some_and(|cached| cached.frame == frame && cached.orientation == orientation);
        if !hit {
            let source = &self.frames[frame].image;
            let base = if orientation.identity() {
                source.clone()
            } else {
                Arc::new(orient(source, orientation))
            };
            *cache = Some(Oriented {
                frame,
                orientation,
                levels: vec![base],
            });
        }
        let cached = cache.as_mut().unwrap();
        // Animations are small by budget; only stills earn a pyramid.
        let level = if self.frames.len() > 1 { 0 } else { level };
        while cached.levels.len() <= level {
            let previous = cached.levels.last().unwrap();
            if previous.width() < 64 || previous.height() < 64 {
                break;
            }
            let half = imageops::resize(
                previous.as_ref(),
                (previous.width() / 2).max(1),
                (previous.height() / 2).max(1),
                FilterType::Triangle,
            );
            cached.levels.push(Arc::new(half));
        }
        let level = level.min(cached.levels.len() - 1);
        (cached.levels[level].clone(), level)
    }
}

fn orient(image: &RgbaImage, orientation: Orientation) -> RgbaImage {
    let mut oriented = match orientation.rotation {
        90 => imageops::rotate90(image),
        180 => imageops::rotate180(image),
        270 => imageops::rotate270(image),
        _ => image.clone(),
    };
    if orientation.flip_horizontal {
        imageops::flip_horizontal_in_place(&mut oriented);
    }
    if orientation.flip_vertical {
        imageops::flip_vertical_in_place(&mut oriented);
    }
    oriented
}

/// Map a pixel of the oriented image back to the source frame.
fn source_pixel(width: u32, height: u32, orientation: Orientation, x: u32, y: u32) -> (u32, u32) {
    let (oriented_width, oriented_height) = if orientation.swaps_axes() {
        (height, width)
    } else {
        (width, height)
    };
    let x = if orientation.flip_horizontal {
        oriented_width - 1 - x
    } else {
        x
    };
    let y = if orientation.flip_vertical {
        oriented_height - 1 - y
    } else {
        y
    };
    match orientation.rotation {
        90 => (y, height - 1 - x),
        180 => (width - 1 - x, height - 1 - y),
        270 => (width - 1 - y, x),
        _ => (x, y),
    }
}

impl Drop for ImageView {
    fn drop(&mut self) {
        tui::backend::queue_kitty_delete(self.kitty_id);
    }
}

#[derive(Clone)]
struct SteelImageView(Arc<ImageView>);

impl Custom for SteelImageView {}

struct ImageRender {
    text: String,
    highlights: Vec<(Range<usize>, Style)>,
    grid_columns: u32,
    grid_rows: u32,
    image_cells: Option<(u32, u32, u32, u32)>,
    canvas: (u32, u32),
    zoom: f64,
    /// Kitty upload for this render, queued by `image-render-apply!` so the
    /// picture changes in the same editor frame as its header. A render that
    /// is dropped as stale never reaches the terminal.
    upload: Mutex<Option<PendingUpload>>,
}

struct PendingUpload {
    id: u32,
    png: Vec<u8>,
    columns: u16,
    rows: u16,
}

#[derive(Clone)]
struct SteelImageRender(Arc<ImageRender>);

impl Custom for SteelImageRender {}

enum OpenOutcome {
    Opened(SteelImageView),
    Error(String),
}

struct OpenCallbackValue(OpenOutcome);

impl TryInto<SteelVal> for OpenCallbackValue {
    type Error = SteelErr;

    fn try_into(self) -> Result<SteelVal, Self::Error> {
        let values = match self.0 {
            OpenOutcome::Opened(view) => vec!["ok".into_steelval()?, view.into_steelval()?],
            OpenOutcome::Error(message) => {
                vec!["error".into_steelval()?, message.into_steelval()?]
            }
        };
        Ok(SteelVal::ListV(values.into()))
    }
}

enum RenderOutcome {
    Rendered(SteelImageRender),
    Closed,
    Error(String),
}

struct RenderCallbackValue(RenderOutcome);

impl TryInto<SteelVal> for RenderCallbackValue {
    type Error = SteelErr;

    fn try_into(self) -> Result<SteelVal, Self::Error> {
        let values = match self.0 {
            RenderOutcome::Rendered(render) => {
                vec!["ok".into_steelval()?, render.into_steelval()?]
            }
            RenderOutcome::Closed => vec!["closed".into_steelval()?, false.into_steelval()?],
            RenderOutcome::Error(message) => {
                vec!["error".into_steelval()?, message.into_steelval()?]
            }
        };
        Ok(SteelVal::ListV(values.into()))
    }
}

fn supported_path(path: String) -> bool {
    Path::new(&path)
        .extension()
        .and_then(|extension| extension.to_str())
        .is_some_and(|extension| {
            SUPPORTED_EXTENSIONS
                .iter()
                .any(|supported| extension.eq_ignore_ascii_case(supported))
        })
}

fn decode_limits(max_pixels: u64) -> Limits {
    let mut limits = Limits::default();
    limits.max_image_width = Some(MAX_DIMENSION);
    limits.max_image_height = Some(MAX_DIMENSION);
    limits.max_alloc = Some(max_pixels.saturating_mul(4));
    limits
}

fn format_label(format: ImageFormat) -> Option<&'static str> {
    Some(match format {
        ImageFormat::Png => "PNG",
        ImageFormat::Jpeg => "JPEG",
        ImageFormat::Gif => "GIF",
        ImageFormat::WebP => "WebP",
        _ => return None,
    })
}

fn frame_delay(delay: image::Delay) -> u32 {
    let (numerator, denominator) = delay.numer_denom_ms();
    if denominator == 0 {
        return DEFAULT_FRAME_DELAY_MS;
    }
    (numerator / denominator).max(MIN_FRAME_DELAY_MS)
}

/// Collect animation frames until the frame or pixel budget runs out.
fn collect_frames<'a>(frames: image::Frames<'a>) -> anyhow::Result<(Vec<Frame>, bool)> {
    let mut collected = Vec::new();
    let mut pixels = 0u64;
    for frame in frames {
        let frame = frame?;
        let delay_ms = frame_delay(frame.delay());
        let image = frame.into_buffer();
        let frame_pixels = u64::from(image.width()) * u64::from(image.height());
        if collected.len() >= MAX_FRAMES
            || (pixels + frame_pixels > MAX_ANIMATION_PIXELS && !collected.is_empty())
        {
            return Ok((collected, true));
        }
        pixels += frame_pixels;
        collected.push(Frame {
            image: Arc::new(image),
            delay_ms,
        });
    }
    Ok((collected, false))
}

fn decode_frames(path: &Path, format: ImageFormat) -> anyhow::Result<(Vec<Frame>, bool)> {
    let reader = || -> anyhow::Result<BufReader<File>> { Ok(BufReader::new(File::open(path)?)) };
    match format {
        ImageFormat::Gif => {
            let mut decoder = GifDecoder::new(reader()?)?;
            decoder.set_limits(decode_limits(MAX_ANIMATION_PIXELS))?;
            return collect_frames(decoder.into_frames());
        }
        ImageFormat::WebP => {
            let decoder = WebPDecoder::new(reader()?)?;
            if decoder.has_animation() {
                return collect_frames(decoder.into_frames());
            }
        }
        ImageFormat::Png => {
            let decoder = PngDecoder::new(reader()?)?;
            if decoder.is_apng()? {
                return collect_frames(decoder.apng()?.into_frames());
            }
        }
        _ => {}
    }

    let mut still = ImageReader::open(path)?.with_guessed_format()?;
    still.limits(decode_limits(MAX_STILL_PIXELS));
    let mut decoder = still.into_decoder()?;
    let orientation = decoder.orientation()?;
    let mut image = DynamicImage::from_decoder(decoder)?;
    image.apply_orientation(orientation);
    Ok((
        vec![Frame {
            image: Arc::new(image.to_rgba8()),
            delay_ms: 0,
        }],
        false,
    ))
}

fn open_view(path: String) -> anyhow::Result<SteelImageView> {
    let (file, canonical, fingerprint) = open_canonical_regular(&path, "image", "image viewer")?;
    anyhow::ensure!(
        fingerprint.len <= MAX_FILE_BYTES,
        "image file exceeds {} MiB",
        MAX_FILE_BYTES / (1024 * 1024)
    );
    drop(file);

    let reader = ImageReader::open(&canonical)?.with_guessed_format()?;
    let format = reader
        .format()
        .ok_or_else(|| anyhow::anyhow!("not a recognised image format"))?;
    let label = format_label(format)
        .ok_or_else(|| anyhow::anyhow!("unsupported image format {format:?}"))?;
    let (width, height) = {
        let mut probe = ImageReader::open(&canonical)?.with_guessed_format()?;
        probe.limits(decode_limits(MAX_STILL_PIXELS));
        probe.into_dimensions()?
    };
    anyhow::ensure!(
        u64::from(width) * u64::from(height) <= MAX_STILL_PIXELS,
        "decoded image exceeds the pixel limit"
    );

    let (frames, truncated) = decode_frames(&canonical, format)?;
    anyhow::ensure!(!frames.is_empty(), "image has no frames");
    anyhow::ensure!(
        frames[0].image.width() > 0 && frames[0].image.height() > 0,
        "image has no pixels"
    );

    Ok(SteelImageView(Arc::new(ImageView {
        path: canonical,
        fingerprint,
        format: label,
        frames,
        truncated,
        kitty_id: next_kitty_id(),
        closed: AtomicBool::new(false),
        oriented: Mutex::new(None),
    })))
}

fn image_view_open_async(cx: &mut Context, path: String, callback: SteelVal) -> anyhow::Result<()> {
    let rooted = callback.as_rooted();
    let future = async move {
        let outcome = tokio::task::spawn_blocking(move || match open_view(path) {
            Ok(view) => OpenOutcome::Opened(view),
            Err(error) => OpenOutcome::Error(error.to_string()),
        })
        .await
        .unwrap_or_else(|error| OpenOutcome::Error(error.to_string()));
        Ok::<_, helix_lsp::Error>(OpenCallbackValue(outcome))
    };
    super::super::create_callback(cx, future, rooted)
}

fn image_view_close(view: &SteelImageView) -> bool {
    let first = !view.0.closed.swap(true, Ordering::AcqRel);
    if first {
        tui::backend::queue_kitty_delete(view.0.kitty_id);
        *view.0.oriented.lock().unwrap() = None;
    }
    first
}

fn image_view_closed(view: &SteelImageView) -> bool {
    view.0.closed.load(Ordering::Acquire)
}

fn image_view_stale(view: &SteelImageView) -> bool {
    image_view_closed(view)
        || fs::metadata(&view.0.path)
            .map(|metadata| FileFingerprint::from_metadata(&metadata) != view.0.fingerprint)
            .unwrap_or(true)
}

fn image_view_path(view: &SteelImageView) -> anyhow::Result<String> {
    view.0
        .path
        .to_str()
        .map(str::to_owned)
        .ok_or_else(|| anyhow::anyhow!("image path is not valid UTF-8"))
}

fn image_view_format(view: &SteelImageView) -> String {
    view.0.format.to_string()
}

fn image_view_width(view: &SteelImageView) -> usize {
    view.0.width() as usize
}

fn image_view_height(view: &SteelImageView) -> usize {
    view.0.height() as usize
}

fn image_view_file_size(view: &SteelImageView) -> usize {
    view.0.fingerprint.len as usize
}

fn image_view_frame_count(view: &SteelImageView) -> usize {
    view.0.frames.len()
}

fn image_view_truncated(view: &SteelImageView) -> bool {
    view.0.truncated
}

fn image_view_frame_delay(view: &SteelImageView, frame: usize) -> usize {
    view.0
        .frames
        .get(frame)
        .map_or(DEFAULT_FRAME_DELAY_MS, |frame| {
            frame.delay_ms.max(MIN_FRAME_DELAY_MS)
        }) as usize
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum Filter {
    Auto,
    Nearest,
    Linear,
    Lanczos,
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum Mode {
    Kitty,
    Unicode,
}

#[derive(Clone, Copy, Debug, PartialEq)]
struct Transform {
    frame: usize,
    orientation: Orientation,
    zoom: f64,
    center_x: f64,
    center_y: f64,
    filter: Filter,
    inspect: Option<(u32, u32)>,
}

fn steel_number(value: &SteelVal) -> Option<f64> {
    match value {
        SteelVal::IntV(value) => Some(*value as f64),
        SteelVal::NumV(value) => Some(*value),
        _ => None,
    }
}

fn steel_text(value: &SteelVal) -> Option<String> {
    match value {
        SteelVal::StringV(value) => Some(value.as_str().to_string()),
        SteelVal::SymbolV(value) => Some(value.as_str().to_string()),
        _ => None,
    }
}

fn steel_bool(value: &SteelVal) -> bool {
    !matches!(value, SteelVal::BoolV(false))
}

/// Parse `(frame rotation flip-h flip-v zoom center-x center-y filter
/// inspect-x inspect-y)`; a negative inspect coordinate means no reticle.
fn parse_transform(values: &[SteelVal]) -> anyhow::Result<Transform> {
    anyhow::ensure!(values.len() == 10, "image transform needs 10 fields");
    let number = |index: usize, name: &str| {
        steel_number(&values[index])
            .filter(|value| value.is_finite())
            .ok_or_else(|| anyhow::anyhow!("image transform {name} must be a finite number"))
    };
    let frame = number(0, "frame")?.max(0.0) as usize;
    let rotation = number(1, "rotation")?.rem_euclid(360.0) as u16;
    anyhow::ensure!(
        matches!(rotation, 0 | 90 | 180 | 270),
        "image rotation must be 0, 90, 180 or 270"
    );
    let zoom = number(4, "zoom")?;
    anyhow::ensure!(zoom > 0.0 && zoom <= 1024.0, "image zoom is out of range");
    let filter = match steel_text(&values[7]).as_deref() {
        Some("auto") => Filter::Auto,
        Some("nearest") => Filter::Nearest,
        Some("linear") => Filter::Linear,
        Some("lanczos") => Filter::Lanczos,
        _ => anyhow::bail!("image filter must be auto, nearest, linear or lanczos"),
    };
    let inspect_x = number(8, "inspect-x")?;
    let inspect_y = number(9, "inspect-y")?;
    let inspect =
        (inspect_x >= 0.0 && inspect_y >= 0.0).then_some((inspect_x as u32, inspect_y as u32));
    Ok(Transform {
        frame,
        orientation: Orientation {
            rotation,
            flip_horizontal: steel_bool(&values[2]),
            flip_vertical: steel_bool(&values[3]),
        },
        zoom,
        center_x: number(5, "center-x")?,
        center_y: number(6, "center-y")?,
        filter,
        inspect,
    })
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum Background {
    Solid([u8; 3]),
    Checker,
}

const CHECKER_LIGHT: [u8; 3] = [204, 204, 204];
const CHECKER_DARK: [u8; 3] = [153, 153, 153];

/// Where the viewport falls on the oriented image and on the cell grid.
#[derive(Clone, Copy, Debug, PartialEq)]
struct Layout {
    /// Integer source crop `(x, y, width, height)` covering the visible part.
    crop: (u32, u32, u32, u32),
    /// The crop's edges in view pixels: `(left, top, right, bottom)`.
    crop_screen: (f64, f64, f64, f64),
    /// Cells the visible image covers: `(column0, row0, column1, row1)`.
    cells: (u32, u32, u32, u32),
}

fn layout(
    image_size: (u32, u32),
    grid: (u32, u32),
    cell: (u32, u32),
    zoom: f64,
    center: (f64, f64),
) -> Option<Layout> {
    let (width, height) = (image_size.0 as f64, image_size.1 as f64);
    let (cell_width, cell_height) = (cell.0 as f64, cell.1 as f64);
    let view_width = grid.0 as f64 * cell_width;
    let view_height = grid.1 as f64 * cell_height;
    let to_screen_x = |x: f64| (x - center.0) * zoom + view_width / 2.0;
    let to_screen_y = |y: f64| (y - center.1) * zoom + view_height / 2.0;

    let left = (center.0 - view_width / (2.0 * zoom)).max(0.0);
    let right = (center.0 + view_width / (2.0 * zoom)).min(width);
    let top = (center.1 - view_height / (2.0 * zoom)).max(0.0);
    let bottom = (center.1 + view_height / (2.0 * zoom)).min(height);
    if right <= left || bottom <= top {
        return None;
    }

    let crop_left = left.floor();
    let crop_top = top.floor();
    let crop_right = right.ceil().min(width);
    let crop_bottom = bottom.ceil().min(height);

    let clamp_cells = |value: f64, limit: u32| value.max(0.0).min(limit as f64) as u32;
    let column0 = clamp_cells((to_screen_x(left) / cell_width + 1e-6).floor(), grid.0);
    let row0 = clamp_cells((to_screen_y(top) / cell_height + 1e-6).floor(), grid.1);
    let column1 = clamp_cells((to_screen_x(right) / cell_width - 1e-6).ceil(), grid.0);
    let row1 = clamp_cells((to_screen_y(bottom) / cell_height - 1e-6).ceil(), grid.1);
    if column1 <= column0 || row1 <= row0 {
        return None;
    }

    Some(Layout {
        crop: (
            crop_left as u32,
            crop_top as u32,
            (crop_right - crop_left).max(1.0) as u32,
            (crop_bottom - crop_top).max(1.0) as u32,
        ),
        crop_screen: (
            to_screen_x(crop_left),
            to_screen_y(crop_top),
            to_screen_x(crop_right),
            to_screen_y(crop_bottom),
        ),
        cells: (column0, row0, column1, row1),
    })
}

fn resize_filter(filter: Filter, zoom: f64) -> FilterType {
    match filter {
        Filter::Nearest => FilterType::Nearest,
        Filter::Linear => FilterType::Triangle,
        Filter::Lanczos => FilterType::Lanczos3,
        Filter::Auto if zoom >= 2.0 => FilterType::Nearest,
        Filter::Auto if zoom < 1.0 => FilterType::Triangle,
        Filter::Auto => FilterType::CatmullRom,
    }
}

fn fill_background(canvas: &mut RgbaImage, background: Background, square: u32) {
    let square = square.max(1);
    for (x, y, pixel) in canvas.enumerate_pixels_mut() {
        let rgb = match background {
            Background::Solid(rgb) => rgb,
            Background::Checker if ((x / square) + (y / square)).is_multiple_of(2) => CHECKER_LIGHT,
            Background::Checker => CHECKER_DARK,
        };
        *pixel = Rgba([rgb[0], rgb[1], rgb[2], 255]);
    }
}

/// Outline the inspected pixel so it stays findable at any zoom: a light ring
/// inside a dark one reads on both bright and dark images.
fn draw_reticle(canvas: &mut RgbaImage, left: f64, top: f64, width: f64, height: f64) {
    let (canvas_width, canvas_height) = (canvas.width() as i64, canvas.height() as i64);
    let mut put = |x: i64, y: i64, rgb: [u8; 3]| {
        if x >= 0 && y >= 0 && x < canvas_width && y < canvas_height {
            canvas.put_pixel(x as u32, y as u32, Rgba([rgb[0], rgb[1], rgb[2], 255]));
        }
    };
    let x0 = left.floor() as i64;
    let y0 = top.floor() as i64;
    let x1 = (left + width).ceil().max(left.floor() + 1.0) as i64 - 1;
    let y1 = (top + height).ceil().max(top.floor() + 1.0) as i64 - 1;
    if x1 - x0 < 2 && y1 - y0 < 2 && (canvas_width < 64 || canvas_height < 64) {
        // Half-block canvases are a few dozen pixels: mark the pixel itself.
        for x in x0..=x1 {
            for y in y0..=y1 {
                put(x, y, [255, 0, 255]);
            }
        }
        return;
    }
    for (ring, rgb) in [(1, [255, 255, 255]), (2, [0, 0, 0])] {
        for x in (x0 - ring)..=(x1 + ring) {
            put(x, y0 - ring, rgb);
            put(x, y1 + ring, rgb);
        }
        for y in (y0 - ring)..=(y1 + ring) {
            put(x0 - ring, y, rgb);
            put(x1 + ring, y, rgb);
        }
    }
    // Short arms make a single small pixel easy to spot in a busy image.
    let middle_x = (x0 + x1) / 2;
    let middle_y = (y0 + y1) / 2;
    for step in 3..9 {
        for (dx, dy) in [(0i64, -1i64), (0, 1), (-1, 0), (1, 0)] {
            let (x, y) = if dx == 0 {
                (middle_x, if dy < 0 { y0 - step } else { y1 + step })
            } else {
                (if dx < 0 { x0 - step } else { x1 + step }, middle_y)
            };
            put(x, y, [255, 255, 255]);
            put(x + dy.abs(), y + dx.abs(), [0, 0, 0]);
        }
    }
}

struct RenderRequest {
    transform: Transform,
    grid: (u32, u32),
    cell: (u32, u32),
    mode: Mode,
    background: Background,
    true_color: bool,
}

fn render_view(view: &ImageView, request: RenderRequest) -> anyhow::Result<ImageRender> {
    let RenderRequest {
        transform,
        grid,
        cell,
        mode,
        background,
        true_color,
    } = request;
    anyhow::ensure!(
        transform.frame < view.frames.len(),
        "frame index out of range"
    );
    let grid = (
        grid.0.max(1),
        grid.1.clamp(1, KITTY_DIACRITICS.len() as u32),
    );
    let orientation = transform.orientation;
    let (width, height) = if orientation.swaps_axes() {
        (view.height(), view.width())
    } else {
        (view.width(), view.height())
    };

    let layout = layout(
        (width, height),
        grid,
        cell,
        transform.zoom,
        (transform.center_x, transform.center_y),
    );

    // The canvas always covers the whole viewport, letterbox included, so the
    // buffer text depends only on the grid: zooming, panning, rotating and
    // animating change pixels, never the placeholder text.
    let (cell_columns, cell_rows) = grid;
    let grid_width = cell_columns as f64 * cell.0 as f64;
    let grid_height = cell_rows as f64 * cell.1 as f64;

    let filter = resize_filter(transform.filter, transform.zoom);
    // Canvas pixels per view pixel.  Kitty stretches the upload over its cells
    // with linear filtering, so smooth upscales ship source-resolution pixels
    // and let the terminal scale; crisp (nearest) zooms render at screen size.
    let (scale_x, scale_y) = match mode {
        Mode::Unicode => (
            cell_columns as f64 / grid_width,
            (cell_rows * 2) as f64 / grid_height,
        ),
        Mode::Kitty => {
            let mut scale = if filter == FilterType::Nearest {
                1.0
            } else {
                (1.0 / transform.zoom).min(1.0)
            };
            let pixels = grid_width * grid_height * scale * scale;
            if pixels > MAX_CANVAS_PIXELS {
                scale *= (MAX_CANVAS_PIXELS / pixels).sqrt();
            }
            (scale, scale)
        }
    };
    let canvas_width = ((grid_width * scale_x).round() as u32).max(1);
    let canvas_height = ((grid_height * scale_y).round() as u32).max(1);
    let mut canvas = RgbaImage::new(canvas_width, canvas_height);
    fill_background(
        &mut canvas,
        background,
        ((8.0 * scale_x).round() as u32).max(1),
    );

    if let Some(layout) = layout {
        // Pick a pyramid level no smaller than the canvas needs.
        let source_per_canvas = 1.0 / (transform.zoom * scale_x.min(scale_y));
        let wanted_level = if source_per_canvas >= 2.0 {
            source_per_canvas.log2().floor() as usize
        } else {
            0
        };
        let (source, level) = view.oriented_level(transform.frame, orientation, wanted_level);
        let divisor = (1u32 << level) as f64;

        let (crop_x, crop_y, crop_width, crop_height) = layout.crop;
        let level_x = ((crop_x as f64 / divisor).floor() as u32).min(source.width() - 1);
        let level_y = ((crop_y as f64 / divisor).floor() as u32).min(source.height() - 1);
        let level_right =
            (((crop_x + crop_width) as f64 / divisor).ceil() as u32).min(source.width());
        let level_bottom =
            (((crop_y + crop_height) as f64 / divisor).ceil() as u32).min(source.height());
        let cropped = imageops::crop_imm(
            source.as_ref(),
            level_x,
            level_y,
            (level_right - level_x).max(1),
            (level_bottom - level_y).max(1),
        )
        .to_image();

        // View-pixel placement of a display coordinate.
        let to_view_x = |x: f64| layout.crop_screen.0 + (x - crop_x as f64) * transform.zoom;
        let to_view_y = |y: f64| layout.crop_screen.1 + (y - crop_y as f64) * transform.zoom;
        let left = to_view_x(level_x as f64 * divisor) * scale_x;
        let top = to_view_y(level_y as f64 * divisor) * scale_y;
        let right = to_view_x(level_right as f64 * divisor) * scale_x;
        let bottom = to_view_y(level_bottom as f64 * divisor) * scale_y;
        let target_width = ((right - left).round() as u32).max(1);
        let target_height = ((bottom - top).round() as u32).max(1);
        let resized = if (target_width, target_height) == cropped.dimensions() {
            cropped
        } else {
            imageops::resize(&cropped, target_width, target_height, filter)
        };
        imageops::overlay(
            &mut canvas,
            &resized,
            left.round() as i64,
            top.round() as i64,
        );

        if let Some((x, y)) = transform.inspect {
            if x < width && y < height {
                draw_reticle(
                    &mut canvas,
                    to_view_x(x as f64) * scale_x,
                    to_view_y(y as f64) * scale_y,
                    transform.zoom * scale_x,
                    transform.zoom * scale_y,
                );
            }
        }
    }

    let mut text = String::new();
    let mut highlights = Vec::new();
    let mut chars = 0usize;
    let mut upload = None;
    match mode {
        Mode::Kitty => {
            upload = Some(PendingUpload {
                id: view.kitty_id,
                png: encode_png_rgb(&DynamicImage::ImageRgba8(canvas).to_rgb8(), true)?,
                columns: cell_columns as u16,
                rows: cell_rows as u16,
            });
            let style = Style::default().fg(placeholder_color(view.kitty_id));
            for row in 0..cell_rows as usize {
                let start = chars;
                let before = text.len();
                for column in 0..cell_columns as usize {
                    push_placeholder_cell(&mut text, row, column);
                }
                chars += text[before..].chars().count();
                highlights.push((start..chars, style));
                if row + 1 < cell_rows as usize {
                    text.push('\n');
                    chars += 1;
                }
            }
        }
        Mode::Unicode => {
            for row in 0..cell_rows {
                for column in 0..cell_columns {
                    let top = composite(canvas.get_pixel(column, row * 2), [0, 0, 0]);
                    let bottom = if row * 2 + 1 < canvas.height() {
                        composite(canvas.get_pixel(column, row * 2 + 1), [0, 0, 0])
                    } else {
                        top
                    };
                    text.push('▀');
                    highlights.push((
                        chars..chars + 1,
                        Style::default()
                            .fg(terminal_color(top, true_color))
                            .bg(terminal_color(bottom, true_color)),
                    ));
                    chars += 1;
                }
                if row + 1 < cell_rows {
                    text.push('\n');
                    chars += 1;
                }
            }
        }
    }

    Ok(ImageRender {
        text,
        highlights,
        grid_columns: grid.0,
        grid_rows: grid.1,
        image_cells: layout.map(|layout| layout.cells),
        canvas: (canvas_width, canvas_height),
        zoom: transform.zoom,
        upload: Mutex::new(upload),
    })
}

fn parse_background(value: &str, theme: [u8; 3]) -> anyhow::Result<Background> {
    Ok(match value {
        "theme" => Background::Solid(theme),
        "checker" => Background::Checker,
        "black" => Background::Solid([0, 0, 0]),
        "white" => Background::Solid([255, 255, 255]),
        _ => anyhow::bail!("image background must be theme, checker, black or white"),
    })
}

#[allow(clippy::too_many_arguments)]
fn image_view_render_async(
    cx: &mut Context,
    view: SteelImageView,
    transform: Vec<SteelVal>,
    columns: usize,
    rows: usize,
    mode: String,
    background: String,
    callback: SteelVal,
) -> anyhow::Result<()> {
    let transform = parse_transform(&transform)?;
    let mode = match mode.as_str() {
        "kitty" => Mode::Kitty,
        "unicode" => Mode::Unicode,
        _ => anyhow::bail!("image render mode must be kitty or unicode"),
    };
    anyhow::ensure!(
        mode != Mode::Kitty || tui::backend::kitty_graphics_available(),
        "Kitty graphics are not available in this terminal"
    );
    anyhow::ensure!(columns > 0 && rows > 0, "image viewport has no cells");
    let theme = theme_background(cx.editor.theme.get("ui.background").bg);
    let background = parse_background(&background, theme)?;
    let true_color = cx.editor.config.load().true_color || crate::true_color();
    let cell = match mode {
        Mode::Kitty => cell_pixels(),
        // Half-block cells are two square pixels by construction.
        Mode::Unicode => {
            let (width, height) = cell_pixels();
            (width, height.max(2))
        }
    };
    let request = RenderRequest {
        transform,
        grid: (
            columns.min(u16::MAX as usize) as u32,
            rows.min(u16::MAX as usize) as u32,
        ),
        cell,
        mode,
        background,
        true_color,
    };
    let rooted = callback.as_rooted();
    let future = async move {
        let outcome = tokio::task::spawn_blocking(move || {
            if view.0.closed.load(Ordering::Acquire) {
                return RenderOutcome::Closed;
            }
            match render_view(&view.0, request) {
                Ok(render) => RenderOutcome::Rendered(SteelImageRender(Arc::new(render))),
                Err(error) => RenderOutcome::Error(error.to_string()),
            }
        })
        .await
        .unwrap_or_else(|error| RenderOutcome::Error(error.to_string()));
        Ok::<_, helix_lsp::Error>(RenderCallbackValue(outcome))
    };
    super::super::create_callback(cx, future, rooted)
}

/// The RGBA value of one oriented pixel, or `#false` outside the image.
fn image_view_sample(
    view: &SteelImageView,
    frame: usize,
    rotation: usize,
    flip_horizontal: bool,
    flip_vertical: bool,
    x: usize,
    y: usize,
) -> anyhow::Result<SteelVal> {
    anyhow::ensure!(!image_view_closed(view), "image view is closed");
    let Some(frame) = view.0.frames.get(frame) else {
        return Ok(SteelVal::BoolV(false));
    };
    let orientation = Orientation {
        rotation: (rotation % 360) as u16,
        flip_horizontal,
        flip_vertical,
    };
    let (width, height) = (frame.image.width(), frame.image.height());
    let (oriented_width, oriented_height) = if orientation.swaps_axes() {
        (height, width)
    } else {
        (width, height)
    };
    if x >= oriented_width as usize || y >= oriented_height as usize {
        return Ok(SteelVal::BoolV(false));
    }
    let (source_x, source_y) = source_pixel(width, height, orientation, x as u32, y as u32);
    let pixel = frame.image.get_pixel(source_x, source_y);
    Ok(SteelVal::ListV(
        pixel
            .0
            .iter()
            .map(|channel| SteelVal::IntV(*channel as isize))
            .collect(),
    ))
}

fn image_render_text(render: &SteelImageRender) -> String {
    render.0.text.clone()
}

/// `(grid-columns grid-rows column0 row0 column1 row1 canvas-width
/// canvas-height zoom)`; the cell rectangle is all zeros when nothing of the
/// image is visible.
fn image_render_metrics(render: &SteelImageRender) -> SteelVal {
    let (column0, row0, column1, row1) = render.0.image_cells.unwrap_or((0, 0, 0, 0));
    let integers = [
        render.0.grid_columns,
        render.0.grid_rows,
        column0,
        row0,
        column1,
        row1,
        render.0.canvas.0,
        render.0.canvas.1,
    ];
    let mut values: Vec<SteelVal> = integers
        .iter()
        .map(|value| SteelVal::IntV(*value as isize))
        .collect();
    values.push(SteelVal::NumV(render.0.zoom));
    SteelVal::ListV(values.into())
}

/// Install the render's colours on the focused view.  `offset` is the char
/// position where the render text starts in the document; the call does
/// nothing and returns false unless the document holds exactly that text there.
fn image_render_apply(cx: &mut Context, render: SteelImageRender, offset: usize) -> bool {
    let view_id = cx.editor.tree.focus;
    let doc_id = cx.editor.tree.get(view_id).doc;
    let Some(doc) = cx.editor.documents.get_mut(&doc_id) else {
        return false;
    };
    let text = doc.text();
    let length = render.0.text.chars().count();
    if offset + length > text.len_chars()
        || text.slice(offset..offset + length) != render.0.text.as_str()
    {
        return false;
    }
    let highlights = render
        .0
        .highlights
        .iter()
        .map(|(range, style)| CustomHighlight {
            range: range.start + offset..range.end + offset,
            style: CustomHighlightStyle::Concrete(*style),
        })
        .collect();
    doc.set_custom_text_annotations(
        view_id,
        DECORATION_NAMESPACE.to_string(),
        CustomTextAnnotations {
            highlights,
            ..Default::default()
        },
    );
    let uploaded = match render.0.upload.lock().unwrap().take() {
        Some(upload) => tui::backend::queue_kitty_upload_retained(
            upload.id,
            upload.png,
            upload.columns,
            upload.rows,
        ),
        None => true,
    };
    if !uploaded {
        log::warn!("image viewer: Kitty graphics upload was refused");
    }
    // Generated content has no save target. Commit the pending edit first so
    // the clean baseline covers it; otherwise history records it after this
    // call and the viewer reads as modified.
    let view = cx.editor.tree.get_mut(view_id);
    doc.append_changes_to_history(view);
    doc.reset_modified();
    true
}

fn image_render_clear(cx: &mut Context) -> bool {
    let view_id = cx.editor.tree.focus;
    let doc_id = cx.editor.tree.get(view_id).doc;
    let Some(doc) = cx.editor.documents.get_mut(&doc_id) else {
        return false;
    };
    doc.clear_custom_text_annotations(view_id, DECORATION_NAMESPACE);
    true
}

/// The focused view's text area in cells, `(columns rows)`, excluding its
/// gutters and statusline.
fn focused_viewport(cx: &mut Context) -> Option<Vec<isize>> {
    let view = cx.editor.tree.try_get(cx.editor.tree.focus)?;
    let doc = cx.editor.documents.get(&view.doc)?;
    let inner = view.inner_area(doc);
    Some(vec![inner.width as isize, inner.height as isize])
}

/// Hide a view's gutters (an image wants every column), or restore the
/// configured ones.  Returns false when the view no longer exists.
fn set_view_gutters(cx: &mut Context, view_id: helix_view::ViewId, hidden: bool) -> bool {
    if !cx.editor.tree.contains(view_id) {
        return false;
    }
    cx.editor.tree.get_mut(view_id).gutters_hidden = hidden;
    true
}

pub(super) fn register(module: &mut BuiltInModule) {
    module
        .register_fn("image-view-supported-path?", supported_path)
        .register_fn_with_ctx(CTX, "image-view-open-async", image_view_open_async)
        .register_fn("image-view-close!", image_view_close)
        .register_fn("image-view-closed?", image_view_closed)
        .register_fn("image-view-stale?", image_view_stale)
        .register_fn("image-view-path", image_view_path)
        .register_fn("image-view-format", image_view_format)
        .register_fn("image-view-width", image_view_width)
        .register_fn("image-view-height", image_view_height)
        .register_fn("image-view-file-size", image_view_file_size)
        .register_fn("image-view-frame-count", image_view_frame_count)
        .register_fn("image-view-truncated?", image_view_truncated)
        .register_fn("image-view-frame-delay", image_view_frame_delay)
        .register_fn_with_ctx(CTX, "image-view-render-async", image_view_render_async)
        .register_fn("image-view-sample", image_view_sample)
        .register_fn("image-render-text", image_render_text)
        .register_fn("image-render-metrics", image_render_metrics)
        .register_fn_with_ctx(CTX, "image-render-apply!", image_render_apply)
        .register_fn_with_ctx(CTX, "image-render-clear!", image_render_clear)
        .register_fn_with_ctx(CTX, "image-view-focused-viewport", focused_viewport)
        .register_fn_with_ctx(CTX, "image-view-set-view-gutters!", set_view_gutters);
}

#[cfg(test)]
mod tests {
    use super::*;
    use image::{codecs::gif::GifEncoder, Delay, Frame as AnimationFrame};
    use std::io::Write;

    fn view_from(frames: Vec<RgbaImage>, delays: Vec<u32>) -> ImageView {
        ImageView {
            path: PathBuf::from("/nonexistent"),
            fingerprint: FileFingerprint::from_metadata(&fs::metadata(".").unwrap()),
            format: "PNG",
            frames: frames
                .into_iter()
                .zip(delays)
                .map(|(image, delay_ms)| Frame {
                    image: Arc::new(image),
                    delay_ms,
                })
                .collect(),
            truncated: false,
            kitty_id: next_kitty_id(),
            closed: AtomicBool::new(false),
            oriented: Mutex::new(None),
        }
    }

    fn gradient(width: u32, height: u32) -> RgbaImage {
        RgbaImage::from_fn(width, height, |x, y| Rgba([x as u8, y as u8, 7, 255]))
    }

    fn transform(zoom: f64, center: (f64, f64)) -> Transform {
        Transform {
            frame: 0,
            orientation: Orientation {
                rotation: 0,
                flip_horizontal: false,
                flip_vertical: false,
            },
            zoom,
            center_x: center.0,
            center_y: center.1,
            filter: Filter::Auto,
            inspect: None,
        }
    }

    #[test]
    fn supported_paths_are_matched_by_extension_case_insensitively() {
        assert!(supported_path("a/b.PNG".into()));
        assert!(supported_path("photo.jpeg".into()));
        assert!(supported_path("anim.webp".into()));
        assert!(!supported_path("notes.txt".into()));
        assert!(!supported_path("png".into()));
    }

    #[test]
    fn source_pixel_inverts_every_orientation() {
        let image = gradient(5, 3);
        for rotation in [0, 90, 180, 270] {
            for flip_horizontal in [false, true] {
                for flip_vertical in [false, true] {
                    let orientation = Orientation {
                        rotation,
                        flip_horizontal,
                        flip_vertical,
                    };
                    let oriented = orient(&image, orientation);
                    for (x, y, pixel) in oriented.enumerate_pixels() {
                        let (sx, sy) = source_pixel(5, 3, orientation, x, y);
                        assert_eq!(image.get_pixel(sx, sy), pixel, "{orientation:?} at {x},{y}");
                    }
                }
            }
        }
    }

    #[test]
    fn fitted_image_is_centered_on_whole_cells() {
        // 80x40 image, 1:1 on a 20x10 grid of 8x16 cells (160x160 px view).
        let layout = layout((80, 40), (20, 10), (8, 16), 1.0, (40.0, 20.0)).unwrap();
        assert_eq!(layout.crop, (0, 0, 80, 40));
        assert_eq!(layout.crop_screen, (40.0, 60.0, 120.0, 100.0));
        // 80 px wide = 10 columns starting at column 5; 40 px tall straddles
        // rows 3..7 because 60/16 and 100/16 are not cell aligned.
        assert_eq!(layout.cells, (5, 3, 15, 7));
    }

    #[test]
    fn zoomed_layout_crops_to_the_visible_window() {
        // Zoom 4 around the centre of a 100x100 image on a 10x5 grid of 10x20
        // cells (100x100 px view) shows 25x25 source pixels.
        let layout = layout((100, 100), (10, 5), (10, 20), 4.0, (50.0, 50.0)).unwrap();
        assert_eq!(layout.crop, (37, 37, 26, 26));
        assert_eq!(layout.cells, (0, 0, 10, 5));
        // Panned completely off the image nothing is visible.
        assert!(layout_none((100, 100), 4.0, (500.0, 50.0)));
    }

    fn layout_none(size: (u32, u32), zoom: f64, center: (f64, f64)) -> bool {
        layout(size, (10, 5), (10, 20), zoom, center).is_none()
    }

    #[test]
    fn unicode_render_emits_one_styled_half_block_per_cell() {
        let view = view_from(vec![gradient(16, 16)], vec![0]);
        let render = render_view(
            &view,
            RenderRequest {
                transform: transform(1.0, (8.0, 8.0)),
                grid: (8, 4),
                cell: (2, 4),
                mode: Mode::Unicode,
                background: Background::Solid([1, 2, 3]),
                true_color: true,
            },
        )
        .unwrap();
        // The 16x16 image at zoom 1 spans the whole 16x16 px grid.
        assert_eq!(render.image_cells, Some((0, 0, 8, 4)));
        assert_eq!(render.canvas, (8, 8));
        let lines: Vec<&str> = render.text.split('\n').collect();
        assert_eq!(lines.len(), 4);
        assert!(lines.iter().all(|line| line.chars().count() == 8));
        assert_eq!(render.highlights.len(), 32);
        assert!(render
            .highlights
            .iter()
            .all(|(range, _)| range.end - range.start == 1));
    }

    #[test]
    fn small_images_are_padded_into_the_middle_of_the_grid() {
        let view = view_from(vec![gradient(4, 4)], vec![0]);
        let render = render_view(
            &view,
            RenderRequest {
                transform: transform(1.0, (2.0, 2.0)),
                grid: (8, 4),
                cell: (2, 4),
                mode: Mode::Unicode,
                background: Background::Solid([1, 2, 3]),
                true_color: true,
            },
        )
        .unwrap();
        assert_eq!(render.image_cells, Some((3, 1, 5, 3)));
        // The letterbox is part of the image, so the text is the full grid.
        let lines: Vec<&str> = render.text.split('\n').collect();
        assert_eq!(lines, vec!["▀▀▀▀▀▀▀▀"; 4]);
        // Only the cells under the image differ from the checker background.
        let style_at = |column: usize, row: usize| render.highlights[row * 8 + column].1;
        assert_ne!(style_at(3, 1), style_at(1, 1));
        assert_eq!(style_at(0, 0), style_at(7, 3));
    }

    #[test]
    fn panning_off_the_image_renders_nothing() {
        let view = view_from(vec![gradient(4, 4)], vec![0]);
        let render = render_view(
            &view,
            RenderRequest {
                transform: transform(1.0, (400.0, 2.0)),
                grid: (8, 4),
                cell: (2, 4),
                mode: Mode::Unicode,
                background: Background::Solid([1, 2, 3]),
                true_color: true,
            },
        )
        .unwrap();
        assert_eq!(render.image_cells, None);
        // Nothing but background: every cell is styled alike row by row.
        assert_eq!(render.text.split('\n').count(), 4);
        assert!(
            render
                .highlights
                .iter()
                .all(|(_, style)| *style == render.highlights[0].1
                    || *style == render.highlights[1].1)
        );
    }

    #[test]
    fn rotation_swaps_the_rendered_footprint() {
        let view = view_from(vec![gradient(8, 4)], vec![0]);
        let mut rotated = transform(1.0, (2.0, 4.0));
        rotated.orientation.rotation = 90;
        let render = render_view(
            &view,
            RenderRequest {
                transform: rotated,
                grid: (8, 4),
                cell: (2, 4),
                mode: Mode::Unicode,
                background: Background::Checker,
                true_color: true,
            },
        )
        .unwrap();
        // Rotated, the 8x4 image is 4 px wide and 8 px tall: 2 columns, 2 rows.
        let (column0, row0, column1, row1) = render.image_cells.unwrap();
        assert_eq!((column1 - column0, row1 - row0), (2, 2));
    }

    #[test]
    fn the_inspector_reticle_changes_the_marked_pixel() {
        let view = view_from(
            vec![RgbaImage::from_pixel(4, 4, Rgba([10, 10, 10, 255]))],
            vec![0],
        );
        let mut inspected = transform(1.0, (2.0, 2.0));
        let plain = render_view(
            &view,
            RenderRequest {
                transform: inspected,
                grid: (2, 1),
                cell: (2, 4),
                mode: Mode::Unicode,
                background: Background::Checker,
                true_color: true,
            },
        )
        .unwrap();
        inspected.inspect = Some((0, 0));
        let marked = render_view(
            &view,
            RenderRequest {
                transform: inspected,
                grid: (2, 1),
                cell: (2, 4),
                mode: Mode::Unicode,
                background: Background::Checker,
                true_color: true,
            },
        )
        .unwrap();
        assert_ne!(plain.highlights[0].1, marked.highlights[0].1);
    }

    #[test]
    fn downscaled_stills_resample_from_a_pyramid_level() {
        let view = view_from(vec![gradient(256, 256)], vec![0]);
        let identity = Orientation {
            rotation: 0,
            flip_horizontal: false,
            flip_vertical: false,
        };
        let (level, index) = view.oriented_level(0, identity, 2);
        assert_eq!(index, 2);
        assert_eq!(level.dimensions(), (64, 64));
        let (base, index) = view.oriented_level(0, identity, 0);
        assert_eq!(index, 0);
        assert_eq!(base.dimensions(), (256, 256));
    }

    #[test]
    fn kitty_renders_hold_their_upload_until_applied() {
        let view = view_from(vec![gradient(8, 4)], vec![0]);
        let render = render_view(
            &view,
            RenderRequest {
                transform: transform(1.0, (4.0, 2.0)),
                grid: (8, 4),
                cell: (2, 4),
                mode: Mode::Kitty,
                background: Background::Solid([1, 2, 3]),
                true_color: true,
            },
        )
        .unwrap();
        let upload = render.upload.lock().unwrap().take().unwrap();
        assert_eq!(upload.id, view.kitty_id);
        // The whole grid is one placement, so letterboxing stays in pixels.
        assert_eq!((upload.columns, upload.rows), (8, 4));
        assert!(upload.png.starts_with(b"\x89PNG"));
    }

    /// Timed render report for a photo-sized still on a large terminal.
    /// Run with `cargo test --release -p helix-term --features steel,git
    /// render_latency_report -- --ignored --nocapture`.
    #[test]
    #[ignore]
    fn render_latency_report() {
        // Noise keeps PNG encoding as expensive as a real photo.
        let mut seed = 0x2545_f491_u32;
        let photo = RgbaImage::from_fn(4000, 3000, |_, _| {
            seed ^= seed << 13;
            seed ^= seed >> 17;
            seed ^= seed << 5;
            let [r, g, b, _] = seed.to_le_bytes();
            Rgba([r, g, b, 255])
        });
        let view = view_from(vec![photo], vec![0]);
        tui::backend::set_kitty_graphics_available(true);
        // 200x55 cells of 10x20 px: a 2000x1100 px viewport.
        let grid = (200, 55);
        let cell = (10, 20);
        let fit = (2000.0 / 4000.0_f64).min(1100.0 / 3000.0);
        let centre = (2000.0, 1500.0);
        let mut rotated = transform(fit, centre);
        rotated.orientation.rotation = 90;
        let cases: Vec<(&str, Transform, Mode)> = vec![
            ("kitty fit", transform(fit, centre), Mode::Kitty),
            ("kitty 100%", transform(1.0, centre), Mode::Kitty),
            ("kitty 400% nearest", transform(4.0, centre), Mode::Kitty),
            ("kitty pan at 100%", transform(1.0, (2250.0, 1500.0)), Mode::Kitty),
            ("kitty rotate 90 fit", rotated, Mode::Kitty),
            ("half-block fit", transform(fit, centre), Mode::Unicode),
        ];
        for (label, transform, mode) in cases {
            let mut times = Vec::new();
            for _ in 0..6 {
                let started = std::time::Instant::now();
                render_view(
                    &view,
                    RenderRequest {
                        transform,
                        grid,
                        cell,
                        mode,
                        background: Background::Solid([30, 30, 46]),
                        true_color: true,
                    },
                )
                .unwrap();
                times.push(started.elapsed().as_secs_f64() * 1000.0);
            }
            let cold = times[0];
            let mut warm = times[1..].to_vec();
            warm.sort_by(|a, b| a.partial_cmp(b).unwrap());
            println!(
                "{label:>22}: cold {cold:7.1} ms, warm median {:6.1} ms",
                warm[warm.len() / 2]
            );
        }
    }

    #[test]
    fn transforms_parse_and_reject_bad_rotation() {
        let values = vec![
            SteelVal::IntV(0),
            SteelVal::IntV(270),
            SteelVal::BoolV(true),
            SteelVal::BoolV(false),
            SteelVal::NumV(1.5),
            SteelVal::IntV(10),
            SteelVal::NumV(2.5),
            "nearest".into_steelval().unwrap(),
            SteelVal::IntV(-1),
            SteelVal::IntV(-1),
        ];
        let parsed = parse_transform(&values).unwrap();
        assert_eq!(parsed.orientation.rotation, 270);
        assert!(parsed.orientation.flip_horizontal);
        assert_eq!(parsed.filter, Filter::Nearest);
        assert_eq!(parsed.inspect, None);

        let mut bad = values.clone();
        bad[1] = SteelVal::IntV(45);
        assert!(parse_transform(&bad).is_err());
    }

    fn write_gif(path: &Path, frames: u32, size: u32) {
        let file = File::create(path).unwrap();
        let mut encoder = GifEncoder::new(file);
        for index in 0..frames {
            let image = RgbaImage::from_pixel(size, size, Rgba([index as u8 * 40, 0, 0, 255]));
            encoder
                .encode_frame(AnimationFrame::from_parts(
                    image,
                    0,
                    0,
                    Delay::from_numer_denom_ms(50, 1),
                ))
                .unwrap();
        }
    }

    #[test]
    fn animated_gifs_decode_every_frame_with_delays() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("anim.gif");
        write_gif(&path, 3, 4);
        let view = open_view(path.to_string_lossy().into_owned()).unwrap();
        assert_eq!(view.0.format, "GIF");
        assert_eq!(image_view_frame_count(&view), 3);
        assert_eq!(image_view_frame_delay(&view, 1), 50);
        assert!(!image_view_truncated(&view));
        assert_eq!(
            image_view_sample(&view, 2, 0, false, false, 0, 0).unwrap(),
            SteelVal::ListV(
                vec![
                    SteelVal::IntV(80),
                    SteelVal::IntV(0),
                    SteelVal::IntV(0),
                    SteelVal::IntV(255)
                ]
                .into()
            )
        );
        assert!(!image_view_stale(&view));
        assert!(image_view_close(&view));
        assert!(!image_view_close(&view));
        assert!(image_view_stale(&view));
    }

    #[test]
    fn non_images_and_directories_are_refused() {
        let directory = tempfile::tempdir().unwrap();
        let text = directory.path().join("notes.png");
        File::create(&text)
            .unwrap()
            .write_all(b"definitely not a png")
            .unwrap();
        assert!(open_view(text.to_string_lossy().into_owned()).is_err());
        assert!(open_view(directory.path().to_string_lossy().into_owned()).is_err());
    }

    #[test]
    fn edits_to_the_file_make_the_view_stale() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("still.png");
        gradient(3, 3).save(&path).unwrap();
        let view = open_view(path.to_string_lossy().into_owned()).unwrap();
        assert_eq!((image_view_width(&view), image_view_height(&view)), (3, 3));
        assert!(!image_view_stale(&view));
        std::thread::sleep(std::time::Duration::from_millis(20));
        gradient(4, 3).save(&path).unwrap();
        assert!(image_view_stale(&view));
    }
}
