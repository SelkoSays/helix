//! Application-owned Kitty graphics operation queue.
//!
//! Generated-buffer code may enqueue bounded PNG uploads and deletions, but
//! only the terminal backend drains them as part of synchronized drawing.
//!
//! Uploads may be *retained*: the backend wipes every image whenever it clears
//! the screen (resize, `:redraw`, resuming from suspend), and a retained image
//! is transmitted again right after that wipe so long-lived views such as an
//! image viewer survive without having to notice the clear themselves.

use std::{
    collections::{HashMap, VecDeque},
    io::{self, Write},
    sync::{
        atomic::{AtomicBool, AtomicU32, Ordering},
        Arc, Mutex, OnceLock,
    },
};

use base64::{engine::general_purpose::STANDARD, Engine as _};

const MAX_PNG_BYTES: usize = 12 * 1024 * 1024;
const CHUNK: usize = 4096;
const MAX_PENDING_OPERATIONS: usize = 256;
const MAX_PENDING_PNG_BYTES: usize = 32 * 1024 * 1024;

#[derive(Clone, Debug, PartialEq, Eq)]
enum Operation {
    Upload {
        id: u32,
        png: Arc<Vec<u8>>,
        columns: u16,
        rows: u16,
    },
    Delete(u32),
    DeleteAll,
}

#[derive(Clone, Debug)]
struct Retained {
    png: Arc<Vec<u8>>,
    columns: u16,
    rows: u16,
}

/// Fallback cell size when the terminal does not report its pixel geometry.
pub const DEFAULT_CELL_WIDTH: u16 = 8;
pub const DEFAULT_CELL_HEIGHT: u16 = 16;

static AVAILABLE: AtomicBool = AtomicBool::new(false);
static OPERATIONS: OnceLock<Mutex<VecDeque<Operation>>> = OnceLock::new();
static RETAINED: OnceLock<Mutex<HashMap<u32, Retained>>> = OnceLock::new();
/// Packed `width << 16 | height` of one terminal cell in pixels; 0 is unknown.
static CELL_SIZE: AtomicU32 = AtomicU32::new(0);

fn operations() -> &'static Mutex<VecDeque<Operation>> {
    OPERATIONS.get_or_init(|| Mutex::new(VecDeque::new()))
}

fn retained() -> &'static Mutex<HashMap<u32, Retained>> {
    RETAINED.get_or_init(|| Mutex::new(HashMap::new()))
}

pub fn set_available(available: bool) {
    AVAILABLE.store(available, Ordering::Release);
    if !available {
        operations().lock().unwrap().clear();
        retained().lock().unwrap().clear();
    }
}

pub fn available() -> bool {
    AVAILABLE.load(Ordering::Acquire)
}

/// Record the terminal's window geometry so placements can match real cell
/// proportions.  Zero pixel sizes (serial lines, some multiplexers) leave the
/// cell size unknown.
pub fn set_window_pixels(columns: u16, rows: u16, pixel_width: u16, pixel_height: u16) {
    let packed = if columns == 0 || rows == 0 || pixel_width == 0 || pixel_height == 0 {
        0
    } else {
        let width = (pixel_width / columns).max(1) as u32;
        let height = (pixel_height / rows).max(1) as u32;
        (width << 16) | height
    };
    CELL_SIZE.store(packed, Ordering::Release);
}

/// The terminal cell size in pixels as reported by the platform, if known.
pub fn reported_cell_size() -> Option<(u16, u16)> {
    match CELL_SIZE.load(Ordering::Acquire) {
        0 => None,
        packed => Some(((packed >> 16) as u16, (packed & 0xffff) as u16)),
    }
}

/// The terminal cell size in pixels, falling back to the near-universal 8x16.
pub fn cell_size() -> (u16, u16) {
    reported_cell_size().unwrap_or((DEFAULT_CELL_WIDTH, DEFAULT_CELL_HEIGHT))
}

fn valid_upload(id: u32, png: &[u8], columns: u16, rows: u16) -> bool {
    available()
        && id != 0
        && id <= 0x00ff_ffff
        && !png.is_empty()
        && png.len() <= MAX_PNG_BYTES
        && columns != 0
        && rows != 0
}

pub fn queue_upload(id: u32, png: Vec<u8>, columns: u16, rows: u16) -> bool {
    if !valid_upload(id, &png, columns, rows) {
        return false;
    }
    push_upload(id, Arc::new(png), columns, rows)
}

/// Queue an upload and remember it so it is re-sent after every screen clear.
/// A later [`queue_delete`] of the same id forgets it.
pub fn queue_upload_retained(id: u32, png: Vec<u8>, columns: u16, rows: u16) -> bool {
    if !valid_upload(id, &png, columns, rows) {
        return false;
    }
    let png = Arc::new(png);
    if !push_upload(id, png.clone(), columns, rows) {
        return false;
    }
    retained()
        .lock()
        .unwrap()
        .insert(id, Retained { png, columns, rows });
    true
}

fn push_upload(id: u32, png: Arc<Vec<u8>>, columns: u16, rows: u16) -> bool {
    let mut operations = operations().lock().unwrap();
    // A newer upload of the same image supersedes one still waiting to be
    // drawn, so rapid re-renders cannot pile up against the byte budget.
    operations.retain(|operation| {
        !matches!(operation, Operation::Upload { id: pending, .. } if *pending == id)
    });
    let pending_png_bytes = operations
        .iter()
        .map(|operation| match operation {
            Operation::Upload { png, .. } => png.len(),
            _ => 0,
        })
        .sum::<usize>();
    if operations.len() >= MAX_PENDING_OPERATIONS
        || pending_png_bytes.saturating_add(png.len()) > MAX_PENDING_PNG_BYTES
    {
        return false;
    }
    operations.push_back(Operation::Upload {
        id,
        png,
        columns,
        rows,
    });
    true
}

pub fn queue_delete(id: u32) {
    retained().lock().unwrap().remove(&id);
    if available() && id != 0 {
        let mut operations = operations().lock().unwrap();
        if operations.len() < MAX_PENDING_OPERATIONS {
            operations.push_back(Operation::Delete(id));
        }
    }
}

pub fn queue_delete_all() {
    if available() {
        let mut operations = operations().lock().unwrap();
        operations.clear();
        operations.push_back(Operation::DeleteAll);
    }
}

/// Queue every retained image for transmission again.  The backend calls this
/// after anything that wiped the terminal's images while the editor keeps
/// running: a screen clear or re-claiming the terminal after a suspend.
pub fn queue_restore_retained() {
    if !available() {
        return;
    }
    let retained = retained().lock().unwrap();
    let mut operations = operations().lock().unwrap();
    for (id, image) in retained.iter() {
        // A pending upload of the same id is newer than the retained copy.
        let pending = operations.iter().any(
            |operation| matches!(operation, Operation::Upload { id: pending, .. } if pending == id),
        );
        if !pending && operations.len() < MAX_PENDING_OPERATIONS {
            operations.push_back(Operation::Upload {
                id: *id,
                png: image.png.clone(),
                columns: image.columns,
                rows: image.rows,
            });
        }
    }
}

pub(super) fn drain(writer: &mut impl Write) -> io::Result<()> {
    if !available() {
        return Ok(());
    }
    let pending = operations().lock().unwrap().drain(..).collect::<Vec<_>>();
    for operation in pending {
        match operation {
            Operation::Upload {
                id,
                png,
                columns,
                rows,
            } => write_upload(writer, id, &png, columns, rows)?,
            Operation::Delete(id) => {
                write!(writer, "\u{1b}_Ga=d,d=I,i={id},q=2\u{1b}\\")?;
            }
            Operation::DeleteAll => {
                write!(writer, "\u{1b}_Ga=d,d=A,q=2\u{1b}\\")?;
            }
        }
    }
    Ok(())
}

fn write_upload(
    writer: &mut impl Write,
    id: u32,
    png: &[u8],
    columns: u16,
    rows: u16,
) -> io::Result<()> {
    let encoded = STANDARD.encode(png);
    let mut chunks = encoded.as_bytes().chunks(CHUNK).peekable();
    let mut first = true;
    while let Some(chunk) = chunks.next() {
        if first {
            write!(
                writer,
                "\u{1b}_Ga=t,f=100,i={id},q=2,m={};",
                u8::from(chunks.peek().is_some())
            )?;
            first = false;
        } else {
            write!(
                writer,
                "\u{1b}_Gq=2,m={};",
                u8::from(chunks.peek().is_some())
            )?;
        }
        writer.write_all(chunk)?;
        write!(writer, "\u{1b}\\")?;
    }
    write!(
        writer,
        "\u{1b}_Ga=p,U=1,i={id},c={columns},r={rows},q=2\u{1b}\\"
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    static TEST_LOCK: Mutex<()> = Mutex::new(());

    #[test]
    fn unsupported_backends_emit_nothing() {
        let _guard = TEST_LOCK.lock().unwrap();
        set_available(false);
        assert!(!queue_upload(7, vec![1, 2, 3], 2, 1));
        let mut output = Vec::new();
        drain(&mut output).unwrap();
        assert!(output.is_empty());
    }

    #[test]
    fn uploads_place_and_delete_with_quiet_protocol_operations() {
        let _guard = TEST_LOCK.lock().unwrap();
        set_available(true);
        assert!(queue_upload(42, vec![1, 2, 3], 3, 2));
        queue_delete(42);
        let mut output = Vec::new();
        drain(&mut output).unwrap();
        let output = String::from_utf8(output).unwrap();
        assert_eq!(
            output,
            "\u{1b}_Ga=t,f=100,i=42,q=2,m=0;AQID\u{1b}\\\
             \u{1b}_Ga=p,U=1,i=42,c=3,r=2,q=2\u{1b}\\\
             \u{1b}_Ga=d,d=I,i=42,q=2\u{1b}\\"
        );

        assert!(queue_upload(43, vec![1; 5000], 1, 1));
        let mut chunked = Vec::new();
        drain(&mut chunked).unwrap();
        let chunked = String::from_utf8(chunked).unwrap();
        assert!(chunked.contains("a=t,f=100,i=43,q=2,m=1"));
        assert!(chunked.contains("\u{1b}_Gq=2,m=0;"));
    }

    #[test]
    fn retained_uploads_return_after_a_clear_until_deleted() {
        let _guard = TEST_LOCK.lock().unwrap();
        set_available(true);
        assert!(queue_upload_retained(9, vec![1, 2, 3], 4, 2));
        let mut first = Vec::new();
        drain(&mut first).unwrap();
        assert!(String::from_utf8(first).unwrap().contains("i=9,"));

        queue_delete_all();
        queue_restore_retained();
        let mut restored = Vec::new();
        drain(&mut restored).unwrap();
        let restored = String::from_utf8(restored).unwrap();
        assert!(restored.starts_with("\u{1b}_Ga=d,d=A,q=2\u{1b}\\"));
        assert!(restored.contains("a=t,f=100,i=9,"));
        assert!(restored.contains("a=p,U=1,i=9,c=4,r=2"));

        queue_delete(9);
        queue_delete_all();
        queue_restore_retained();
        let mut cleared = Vec::new();
        drain(&mut cleared).unwrap();
        assert!(!String::from_utf8(cleared).unwrap().contains("a=t"));
    }

    #[test]
    fn a_newer_upload_replaces_a_pending_one_with_the_same_id() {
        let _guard = TEST_LOCK.lock().unwrap();
        set_available(true);
        drain(&mut Vec::new()).unwrap();
        // Three of these exceed the pending budget; one fits easily.
        let large = vec![7; MAX_PENDING_PNG_BYTES / 3 + 1];
        for _ in 0..4 {
            assert!(queue_upload(11, large.clone(), 4, 2));
        }
        assert!(queue_upload(12, large.clone(), 4, 2));
        assert!(!queue_upload(13, large, 4, 2));
        let mut out = Vec::new();
        drain(&mut out).unwrap();
        let out = String::from_utf8_lossy(&out);
        assert_eq!(out.matches("a=p,U=1,i=11,").count(), 1);
    }

    #[test]
    fn cell_size_is_derived_from_window_pixels() {
        let _guard = TEST_LOCK.lock().unwrap();
        set_window_pixels(100, 40, 1000, 800);
        assert_eq!(reported_cell_size(), Some((10, 20)));
        assert_eq!(cell_size(), (10, 20));
        set_window_pixels(100, 40, 0, 0);
        assert_eq!(reported_cell_size(), None);
        assert_eq!(cell_size(), (DEFAULT_CELL_WIDTH, DEFAULT_CELL_HEIGHT));
    }
}
