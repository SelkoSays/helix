//! Shared Kitty graphics helpers for generated image content.
//!
//! Images are shown through Kitty's Unicode placeholders: an uploaded image
//! gets a virtual placement, and ordinary buffer text made of U+10EEEE cells
//! — coloured with the image id and marked with row/column diacritics — tells
//! the terminal where each slice of the image goes.  Because the image lives
//! in buffer cells, it scrolls, clips and is overdrawn by popups exactly like
//! text.  Steel never writes terminal escapes; uploads go through the
//! backend's bounded queue.

use std::sync::atomic::{AtomicU32, Ordering};

use helix_view::graphics::Color;
use image::{
    codecs::png::{CompressionType, FilterType as PngFilter, PngEncoder},
    ExtendedColorType, ImageEncoder, RgbImage, Rgba, RgbaImage,
};

pub(super) const KITTY_PLACEHOLDER: char = '\u{10eeee}';

/// Kitty's `rowcolumn-diacritics` table: the diacritic at index `n` encodes
/// row or column `n` of a placeholder cell.
pub(super) const KITTY_DIACRITICS: [char; 297] = [
    '\u{0305}',
    '\u{030d}',
    '\u{030e}',
    '\u{0310}',
    '\u{0312}',
    '\u{033d}',
    '\u{033e}',
    '\u{033f}',
    '\u{0346}',
    '\u{034a}',
    '\u{034b}',
    '\u{034c}',
    '\u{0350}',
    '\u{0351}',
    '\u{0352}',
    '\u{0357}',
    '\u{035b}',
    '\u{0363}',
    '\u{0364}',
    '\u{0365}',
    '\u{0366}',
    '\u{0367}',
    '\u{0368}',
    '\u{0369}',
    '\u{036a}',
    '\u{036b}',
    '\u{036c}',
    '\u{036d}',
    '\u{036e}',
    '\u{036f}',
    '\u{0483}',
    '\u{0484}',
    '\u{0485}',
    '\u{0486}',
    '\u{0487}',
    '\u{0592}',
    '\u{0593}',
    '\u{0594}',
    '\u{0595}',
    '\u{0597}',
    '\u{0598}',
    '\u{0599}',
    '\u{059c}',
    '\u{059d}',
    '\u{059e}',
    '\u{059f}',
    '\u{05a0}',
    '\u{05a1}',
    '\u{05a8}',
    '\u{05a9}',
    '\u{05ab}',
    '\u{05ac}',
    '\u{05af}',
    '\u{05c4}',
    '\u{0610}',
    '\u{0611}',
    '\u{0612}',
    '\u{0613}',
    '\u{0614}',
    '\u{0615}',
    '\u{0616}',
    '\u{0617}',
    '\u{0657}',
    '\u{0658}',
    '\u{0659}',
    '\u{065a}',
    '\u{065b}',
    '\u{065d}',
    '\u{065e}',
    '\u{06d6}',
    '\u{06d7}',
    '\u{06d8}',
    '\u{06d9}',
    '\u{06da}',
    '\u{06db}',
    '\u{06dc}',
    '\u{06df}',
    '\u{06e0}',
    '\u{06e1}',
    '\u{06e2}',
    '\u{06e4}',
    '\u{06e7}',
    '\u{06e8}',
    '\u{06eb}',
    '\u{06ec}',
    '\u{0730}',
    '\u{0732}',
    '\u{0733}',
    '\u{0735}',
    '\u{0736}',
    '\u{073a}',
    '\u{073d}',
    '\u{073f}',
    '\u{0740}',
    '\u{0741}',
    '\u{0743}',
    '\u{0745}',
    '\u{0747}',
    '\u{0749}',
    '\u{074a}',
    '\u{07eb}',
    '\u{07ec}',
    '\u{07ed}',
    '\u{07ee}',
    '\u{07ef}',
    '\u{07f0}',
    '\u{07f1}',
    '\u{07f3}',
    '\u{0816}',
    '\u{0817}',
    '\u{0818}',
    '\u{0819}',
    '\u{081b}',
    '\u{081c}',
    '\u{081d}',
    '\u{081e}',
    '\u{081f}',
    '\u{0820}',
    '\u{0821}',
    '\u{0822}',
    '\u{0823}',
    '\u{0825}',
    '\u{0826}',
    '\u{0827}',
    '\u{0829}',
    '\u{082a}',
    '\u{082b}',
    '\u{082c}',
    '\u{082d}',
    '\u{0951}',
    '\u{0953}',
    '\u{0954}',
    '\u{0f82}',
    '\u{0f83}',
    '\u{0f86}',
    '\u{0f87}',
    '\u{135d}',
    '\u{135e}',
    '\u{135f}',
    '\u{17dd}',
    '\u{193a}',
    '\u{1a17}',
    '\u{1a75}',
    '\u{1a76}',
    '\u{1a77}',
    '\u{1a78}',
    '\u{1a79}',
    '\u{1a7a}',
    '\u{1a7b}',
    '\u{1a7c}',
    '\u{1b6b}',
    '\u{1b6d}',
    '\u{1b6e}',
    '\u{1b6f}',
    '\u{1b70}',
    '\u{1b71}',
    '\u{1b72}',
    '\u{1b73}',
    '\u{1cd0}',
    '\u{1cd1}',
    '\u{1cd2}',
    '\u{1cda}',
    '\u{1cdb}',
    '\u{1ce0}',
    '\u{1dc0}',
    '\u{1dc1}',
    '\u{1dc3}',
    '\u{1dc4}',
    '\u{1dc5}',
    '\u{1dc6}',
    '\u{1dc7}',
    '\u{1dc8}',
    '\u{1dc9}',
    '\u{1dcb}',
    '\u{1dcc}',
    '\u{1dd1}',
    '\u{1dd2}',
    '\u{1dd3}',
    '\u{1dd4}',
    '\u{1dd5}',
    '\u{1dd6}',
    '\u{1dd7}',
    '\u{1dd8}',
    '\u{1dd9}',
    '\u{1dda}',
    '\u{1ddb}',
    '\u{1ddc}',
    '\u{1ddd}',
    '\u{1dde}',
    '\u{1ddf}',
    '\u{1de0}',
    '\u{1de1}',
    '\u{1de2}',
    '\u{1de3}',
    '\u{1de4}',
    '\u{1de5}',
    '\u{1de6}',
    '\u{1dfe}',
    '\u{20d0}',
    '\u{20d1}',
    '\u{20d4}',
    '\u{20d5}',
    '\u{20d6}',
    '\u{20d7}',
    '\u{20db}',
    '\u{20dc}',
    '\u{20e1}',
    '\u{20e7}',
    '\u{20e9}',
    '\u{20f0}',
    '\u{2cef}',
    '\u{2cf0}',
    '\u{2cf1}',
    '\u{2de0}',
    '\u{2de1}',
    '\u{2de2}',
    '\u{2de3}',
    '\u{2de4}',
    '\u{2de5}',
    '\u{2de6}',
    '\u{2de7}',
    '\u{2de8}',
    '\u{2de9}',
    '\u{2dea}',
    '\u{2deb}',
    '\u{2dec}',
    '\u{2ded}',
    '\u{2dee}',
    '\u{2def}',
    '\u{2df0}',
    '\u{2df1}',
    '\u{2df2}',
    '\u{2df3}',
    '\u{2df4}',
    '\u{2df5}',
    '\u{2df6}',
    '\u{2df7}',
    '\u{2df8}',
    '\u{2df9}',
    '\u{2dfa}',
    '\u{2dfb}',
    '\u{2dfc}',
    '\u{2dfd}',
    '\u{2dfe}',
    '\u{2dff}',
    '\u{a66f}',
    '\u{a67c}',
    '\u{a67d}',
    '\u{a6f0}',
    '\u{a6f1}',
    '\u{a8e0}',
    '\u{a8e1}',
    '\u{a8e2}',
    '\u{a8e3}',
    '\u{a8e4}',
    '\u{a8e5}',
    '\u{a8e6}',
    '\u{a8e7}',
    '\u{a8e8}',
    '\u{a8e9}',
    '\u{a8ea}',
    '\u{a8eb}',
    '\u{a8ec}',
    '\u{a8ed}',
    '\u{a8ee}',
    '\u{a8ef}',
    '\u{a8f0}',
    '\u{a8f1}',
    '\u{aab0}',
    '\u{aab2}',
    '\u{aab3}',
    '\u{aab7}',
    '\u{aab8}',
    '\u{aabe}',
    '\u{aabf}',
    '\u{aac1}',
    '\u{fe20}',
    '\u{fe21}',
    '\u{fe22}',
    '\u{fe23}',
    '\u{fe24}',
    '\u{fe25}',
    '\u{fe26}',
    '\u{10a0f}',
    '\u{10a38}',
    '\u{1d185}',
    '\u{1d186}',
    '\u{1d187}',
    '\u{1d188}',
    '\u{1d189}',
    '\u{1d1aa}',
    '\u{1d1ab}',
    '\u{1d1ac}',
    '\u{1d1ad}',
    '\u{1d242}',
    '\u{1d243}',
    '\u{1d244}',
];

static NEXT_KITTY_ID: AtomicU32 = AtomicU32::new(1);

/// Allocate a fresh, non-zero 24-bit Kitty image id.
pub(super) fn next_kitty_id() -> u32 {
    loop {
        let id = NEXT_KITTY_ID.fetch_add(1, Ordering::Relaxed) & 0x00ff_ffff;
        if id != 0 {
            return id;
        }
    }
}

/// The terminal cell size in pixels (width, height); 8x16 when unreported.
pub(super) fn cell_pixels() -> (u32, u32) {
    let (width, height) = tui::backend::terminal_cell_size();
    (u32::from(width.max(1)), u32::from(height.max(1)))
}

/// The foreground colour that addresses image `id` from placeholder cells.
pub(super) fn placeholder_color(id: u32) -> Color {
    Color::Rgb((id >> 16) as u8, (id >> 8) as u8, id as u8)
}

/// Append one placeholder cell for `row`/`column` of an image.
///
/// Cells inside the diacritic table carry explicit row and column marks, which
/// is robust against terminals redrawing a single changed cell.  Cells past the
/// table rely on Kitty's left-neighbour inference (same row, column + 1).
pub(super) fn push_placeholder_cell(text: &mut String, row: usize, column: usize) {
    text.push(KITTY_PLACEHOLDER);
    if let Some(column_mark) = KITTY_DIACRITICS.get(column) {
        text.push(KITTY_DIACRITICS[row.min(KITTY_DIACRITICS.len() - 1)]);
        text.push(*column_mark);
    }
}

/// Choose the cell rectangle a Kitty placement should occupy.  Kitty stretches
/// the image to exactly fill it, so the aspect ratio has to live in the cell
/// counts, not in the pixels.  `cell` is the terminal cell size in pixels.
pub(super) fn kitty_cells(
    width: u32,
    height: u32,
    max_columns: u32,
    max_rows: u32,
    cell: (u32, u32),
) -> (u32, u32) {
    if width == 0 || height == 0 || max_columns == 0 || max_rows == 0 {
        return (0, 0);
    }
    let (cell_width, cell_height) = (cell.0.max(1) as f32, cell.1.max(1) as f32);
    let aspect = cell_height / cell_width;
    let natural_columns = width.div_ceil(cell.0.max(1)).max(1);
    let mut columns = natural_columns.min(max_columns).max(1);
    let rows_for = |columns: u32| {
        (((columns as f32 * height as f32) / (width as f32 * aspect)).round() as u32).max(1)
    };
    let mut rows = rows_for(columns);
    if rows > max_rows {
        rows = max_rows;
        columns = (((rows as f32 * aspect * width as f32) / height as f32).round() as u32)
            .clamp(1, max_columns);
    }
    (columns, rows)
}

/// Scale `(width, height)` to fit inside the bounds while preserving the
/// aspect ratio, and never enlarge: an image smaller than the pane should stay
/// its own size rather than being blown up to fill it.
pub(super) fn fit_dimensions(
    width: u32,
    height: u32,
    max_width: u32,
    max_height: u32,
) -> (u32, u32) {
    if width == 0 || height == 0 || max_width == 0 || max_height == 0 {
        return (0, 0);
    }
    let scale = (max_width as f32 / width as f32)
        .min(max_height as f32 / height as f32)
        .min(1.0);
    (
        ((width as f32 * scale).round() as u32).max(1),
        ((height as f32 * scale).round() as u32).max(1),
    )
}

/// Encode RGBA pixels as PNG.  `fast` trades size for latency, which suits
/// interactive re-renders whose bytes never leave the local terminal pipe.
pub(super) fn encode_png(image: &RgbaImage, fast: bool) -> anyhow::Result<Vec<u8>> {
    let mut png = Vec::new();
    let encoder = if fast {
        PngEncoder::new_with_quality(&mut png, CompressionType::Fast, PngFilter::Sub)
    } else {
        PngEncoder::new(&mut png)
    };
    encoder.write_image(
        image.as_raw(),
        image.width(),
        image.height(),
        ExtendedColorType::Rgba8,
    )?;
    Ok(png)
}

/// Encode opaque RGB pixels as PNG; a quarter smaller than RGBA for canvases
/// whose transparency is already composited onto a background.
pub(super) fn encode_png_rgb(image: &RgbImage, fast: bool) -> anyhow::Result<Vec<u8>> {
    let mut png = Vec::new();
    let encoder = if fast {
        PngEncoder::new_with_quality(&mut png, CompressionType::Fast, PngFilter::Sub)
    } else {
        PngEncoder::new(&mut png)
    };
    encoder.write_image(
        image.as_raw(),
        image.width(),
        image.height(),
        ExtendedColorType::Rgb8,
    )?;
    Ok(png)
}

/// Alpha-composite one pixel over an opaque background colour.
pub(super) fn composite(pixel: &Rgba<u8>, background: [u8; 3]) -> [u8; 3] {
    let alpha = u16::from(pixel[3]);
    let inverse = 255 - alpha;
    [
        ((u16::from(pixel[0]) * alpha + u16::from(background[0]) * inverse) / 255) as u8,
        ((u16::from(pixel[1]) * alpha + u16::from(background[1]) * inverse) / 255) as u8,
        ((u16::from(pixel[2]) * alpha + u16::from(background[2]) * inverse) / 255) as u8,
    ]
}

/// A terminal colour for `rgb`, quantized to the 6x6x6 cube without truecolor.
pub(super) fn terminal_color(rgb: [u8; 3], true_color: bool) -> Color {
    if true_color {
        Color::Rgb(rgb[0], rgb[1], rgb[2])
    } else {
        let red = ((u16::from(rgb[0]) * 5 + 127) / 255) as u8;
        let green = ((u16::from(rgb[1]) * 5 + 127) / 255) as u8;
        let blue = ((u16::from(rgb[2]) * 5 + 127) / 255) as u8;
        Color::Indexed(16 + 36 * red + 6 * green + blue)
    }
}

/// Same resolution as `theme_background`, but an unset foreground means "the
/// terminal's default text colour", which is light rather than black.
pub(super) fn theme_foreground(color: Option<Color>) -> [u8; 3] {
    match color {
        Some(Color::Reset) | None => [220, 220, 220],
        color => theme_background(color),
    }
}

/// Resolve a theme background to concrete RGB for compositing.
pub(super) fn theme_background(color: Option<Color>) -> [u8; 3] {
    match color {
        Some(Color::Rgb(red, green, blue)) => [red, green, blue],
        Some(Color::Black | Color::Reset) | None => [0, 0, 0],
        Some(Color::White | Color::LightGray) => [220, 220, 220],
        Some(Color::Gray) => [128, 128, 128],
        Some(Color::Red | Color::LightRed) => [205, 49, 49],
        Some(Color::Green | Color::LightGreen) => [13, 188, 121],
        Some(Color::Yellow | Color::LightYellow) => [229, 229, 16],
        Some(Color::Blue | Color::LightBlue) => [36, 114, 200],
        Some(Color::Magenta | Color::LightMagenta) => [188, 63, 188],
        Some(Color::Cyan | Color::LightCyan) => [17, 168, 205],
        Some(Color::Indexed(index)) => ansi256_rgb(index),
    }
}

fn ansi256_rgb(index: u8) -> [u8; 3] {
    if index < 16 {
        return match index {
            0 => [0, 0, 0],
            1 => [128, 0, 0],
            2 => [0, 128, 0],
            3 => [128, 128, 0],
            4 => [0, 0, 128],
            5 => [128, 0, 128],
            6 => [0, 128, 128],
            7 => [192, 192, 192],
            8 => [128, 128, 128],
            9 => [255, 0, 0],
            10 => [0, 255, 0],
            11 => [255, 255, 0],
            12 => [0, 0, 255],
            13 => [255, 0, 255],
            14 => [0, 255, 255],
            _ => [255, 255, 255],
        };
    }
    if index >= 232 {
        let level = 8 + (index - 232) * 10;
        return [level, level, level];
    }
    let index = index - 16;
    let level = |value: u8| if value == 0 { 0 } else { 55 + value * 40 };
    [level(index / 36), level((index % 36) / 6), level(index % 6)]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn diacritic_table_matches_kittys_full_ordered_list() {
        assert_eq!(KITTY_DIACRITICS.len(), 297);
        assert_eq!(KITTY_DIACRITICS[0], '\u{0305}');
        assert_eq!(KITTY_DIACRITICS[63], '\u{0658}');
        assert_eq!(KITTY_DIACRITICS[296], '\u{1d244}');
        assert!(KITTY_DIACRITICS.windows(2).all(|pair| pair[0] < pair[1]));
    }

    #[test]
    fn placeholder_cells_are_explicit_inside_the_table_and_inferred_past_it() {
        let mut text = String::new();
        push_placeholder_cell(&mut text, 2, 5);
        assert_eq!(text, "\u{10eeee}\u{030e}\u{033d}");

        let mut wide = String::new();
        push_placeholder_cell(&mut wide, 0, 300);
        assert_eq!(wide, "\u{10eeee}");
    }

    #[test]
    fn placeholder_color_encodes_the_low_24_bits() {
        assert_eq!(placeholder_color(0x012345), Color::Rgb(0x01, 0x23, 0x45));
    }

    #[test]
    fn fitting_preserves_aspect_and_never_enlarges() {
        assert_eq!(fit_dimensions(400, 100, 80, 120), (80, 20));
        assert_eq!(fit_dimensions(100, 400, 80, 40), (10, 40));
        assert_eq!(fit_dimensions(30, 20, 80, 120), (30, 20));
    }

    #[test]
    fn kitty_cells_account_for_the_real_cell_aspect() {
        // A square image needs half as many rows as columns on a 1:2 cell.
        assert_eq!(kitty_cells(256, 256, 64, 64, (8, 16)), (32, 16));
        // A 10x20 cell has the same aspect but fewer columns per pixel.
        assert_eq!(kitty_cells(200, 200, 64, 64, (10, 20)), (20, 10));
        // Square cells need equal rows and columns.
        assert_eq!(kitty_cells(160, 160, 64, 64, (10, 10)), (16, 16));
        // Row-limited images shed columns instead of stretching.
        let (columns, rows) = kitty_cells(100, 4000, 64, 10, (8, 16));
        assert_eq!(rows, 10);
        assert!(
            columns < 13,
            "columns {columns} should shrink with the rows"
        );
    }

    #[test]
    fn indexed_color_quantization_is_used_without_truecolor() {
        assert!(matches!(
            terminal_color([255, 0, 0], false),
            Color::Indexed(_)
        ));
        assert_eq!(composite(&Rgba([255, 255, 255, 0]), [3, 4, 5]), [3, 4, 5]);
    }

    #[test]
    fn fast_png_encoding_round_trips() {
        let image = RgbaImage::from_pixel(3, 2, Rgba([10, 20, 30, 255]));
        let png = encode_png(&image, true).unwrap();
        let decoded = image::load_from_memory(&png).unwrap().to_rgba8();
        assert_eq!(decoded, image);
    }
}
