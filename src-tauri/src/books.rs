//! Opened books (EPUB archives and MOBI/AZW3 files) and the `turn://` protocol.
//!
//! The frontend never receives the whole file. For EPUB it asks for the zip
//! directory once (`open_book`) and fetches entries on demand; for MOBI/AZW3 it
//! receives the file size and fetches byte ranges from
//! `http://turn.localhost/<book-id>/<start>-<end>`. Each request is answered from
//! a worker thread so large reads never block the UI.
//!
//! On Android, books arrive as `content://` URIs that are only readable for a
//! while, so they are first copied into the app's own storage (`import_book`).

use std::{
    collections::HashMap,
    fs::File,
    io::{BufReader, Read, Seek, SeekFrom},
    path::{Path, PathBuf},
    sync::{
        atomic::{AtomicU64, Ordering},
        Arc, Mutex, RwLock,
    },
};

use percent_encoding::percent_decode_str;
use serde::Serialize;
use tauri::{
    http::{header, Request, Response, StatusCode},
    AppHandle, Manager, Runtime, State, UriSchemeContext, UriSchemeResponder,
};
use zip::ZipArchive;

const EXTENSIONS: &[&str] = &["epub", "mobi", "azw3", "azw"];

fn has_supported_ext(path: &Path) -> bool {
    path.extension()
        .and_then(|e| e.to_str())
        .is_some_and(|ext| EXTENSIONS.iter().any(|&s| ext.eq_ignore_ascii_case(s)))
}

enum Book {
    Zip {
        archive: Mutex<ZipArchive<BufReader<File>>>,
        index: HashMap<String, usize>,
    },
    Mobi {
        file: Mutex<File>,
        size: u64,
    },
}

impl Book {
    fn read(&self, name: &str) -> Option<(Vec<u8>, &'static str)> {
        match self {
            Book::Zip { archive, index } => {
                let i = *index.get(name)?;
                let mut archive = archive.lock().ok()?;
                let mut file = archive.by_index(i).ok()?;
                let mut buf = Vec::with_capacity(file.size() as usize);
                file.read_to_end(&mut buf).ok()?;
                Some((buf, mime_of(name)))
            }
            Book::Mobi { file, size } => {
                let (s, e) = name.split_once('-')?;
                let start: u64 = s.parse().ok()?;
                let end: u64 = e.parse::<u64>().ok()?.min(*size);
                if start > end {
                    return None;
                }
                if start == end {
                    return Some((Vec::new(), "application/octet-stream"));
                }
                let len = usize::try_from(end - start).ok()?;
                let mut buf = vec![0u8; len];
                let mut f = file.lock().ok()?;
                f.seek(SeekFrom::Start(start)).ok()?;
                f.read_exact(&mut buf).ok()?;
                Some((buf, "application/octet-stream"))
            }
        }
    }
}

#[derive(Default)]
pub struct Books {
    next: AtomicU64,
    map: RwLock<HashMap<u64, Arc<Book>>>,
}

impl Books {
    fn get(&self, id: u64) -> Option<Arc<Book>> {
        self.map.read().ok()?.get(&id).cloned()
    }
}

#[derive(Serialize)]
pub struct Entry {
    name: String,
    size: u64,
}

#[derive(Serialize)]
#[serde(tag = "format", rename_all = "lowercase")]
pub enum Opened {
    Epub { id: u64, entries: Vec<Entry> },
    Mobi { id: u64, size: u64 },
}

enum OpenedKind {
    Epub(Vec<Entry>),
    Mobi(u64),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum MobiKind {
    Mobi,
    Kf8,
}

fn read_prefix(file: &mut File, buf: &mut [u8]) -> Result<usize, String> {
    let mut total = 0;
    while total < buf.len() {
        let n = file.read(&mut buf[total..]).map_err(|e| format!("无法读取文件：{e}"))?;
        if n == 0 {
            break;
        }
        total += n;
    }
    Ok(total)
}

fn be_u16(b: &[u8], off: usize) -> Option<u16> {
    let s = b.get(off..off + 2)?;
    Some(u16::from_be_bytes([s[0], s[1]]))
}

fn be_u32(b: &[u8], off: usize) -> Option<u32> {
    let s = b.get(off..off + 4)?;
    Some(u32::from_be_bytes([s[0], s[1], s[2], s[3]]))
}

fn inspect_mobi(file: &mut File, size: u64) -> Result<MobiKind, String> {
    let invalid = || "不是有效的 MOBI/AZW3 文件".to_string();
    if size < 78 {
        return Err(invalid());
    }
    let mut pdb = [0u8; 78];
    file.seek(SeekFrom::Start(0)).map_err(|e| format!("无法读取文件：{e}"))?;
    file.read_exact(&mut pdb).map_err(|_| invalid())?;
    if &pdb[60..68] != b"BOOKMOBI" {
        return Err(invalid());
    }
    let num_records = be_u16(&pdb, 76).ok_or_else(invalid)? as usize;
    let table_bytes = (num_records as u64).checked_mul(8).ok_or_else(invalid)?;
    if num_records == 0 || size < 78u64.saturating_add(table_bytes) {
        return Err(invalid());
    }

    let mut table = vec![0u8; num_records * 8];
    file.read_exact(&mut table).map_err(|_| invalid())?;
    let record_range = |idx: usize| -> Option<(u64, u64)> {
        let start = u64::from(be_u32(&table, idx * 8)?);
        let end = if idx + 1 < num_records {
            u64::from(be_u32(&table, (idx + 1) * 8)?)
        } else {
            size
        };
        (start < end && end <= size).then_some((start, end))
    };

    let (rec0_start, rec0_end) = record_range(0).ok_or_else(invalid)?;
    let rec0_len = ((rec0_end - rec0_start).min(256 * 1024)) as usize;
    if rec0_len < 20 {
        return Err(invalid());
    }
    let mut rec0 = vec![0u8; rec0_len];
    file.seek(SeekFrom::Start(rec0_start)).map_err(|e| format!("无法读取文件：{e}"))?;
    file.read_exact(&mut rec0).map_err(|_| invalid())?;
    if &rec0[16..20] != b"MOBI" {
        return Err(invalid());
    }

    let encryption = be_u16(&rec0, 12).ok_or_else(invalid)?;
    if encryption != 0 {
        return Err("暂不支持受 DRM 保护的电子书".into());
    }
    let compression = be_u16(&rec0, 0).ok_or_else(invalid)?;
    if !matches!(compression, 1 | 2 | 17480) {
        return Err("不支持的 MOBI 压缩格式".into());
    }

    let version = be_u32(&rec0, 36).unwrap_or(0);
    if version >= 8 {
        return Ok(MobiKind::Kf8);
    }

    if rec0.len() >= 132 {
        let mobi_len = be_u32(&rec0, 20).unwrap_or(0) as usize;
        let exth_flag = be_u32(&rec0, 128).unwrap_or(0);
        if exth_flag & 0x40 != 0 {
            let exth_off = 16usize.saturating_add(mobi_len);
            if rec0.get(exth_off..exth_off.saturating_add(4)) == Some(b"EXTH")
                && rec0.len() >= exth_off + 12
            {
                let count = be_u32(&rec0, exth_off + 8).unwrap_or(0) as usize;
                let mut pos = exth_off + 12;
                for _ in 0..count {
                    let Some(rec_type) = be_u32(&rec0, pos) else { break };
                    let Some(rec_len_u32) = be_u32(&rec0, pos + 4) else { break };
                    let rec_len = rec_len_u32 as usize;
                    if rec_len < 8 || pos.saturating_add(rec_len) > rec0.len() {
                        break;
                    }
                    if rec_type == 121 && rec_len == 12 {
                        let boundary = be_u32(&rec0, pos + 8).unwrap_or(u32::MAX) as usize;
                        if boundary < num_records {
                            if let Some((b_start, b_end)) = record_range(boundary) {
                                if b_end - b_start >= 20 {
                                    let mut b_rec = [0u8; 20];
                                    file.seek(SeekFrom::Start(b_start))
                                        .map_err(|e| format!("无法读取文件：{e}"))?;
                                    if file.read_exact(&mut b_rec).is_ok() && &b_rec[16..20] == b"MOBI" {
                                        if be_u16(&b_rec, 12).unwrap_or(0) != 0 {
                                            return Err("暂不支持受 DRM 保护的电子书".into());
                                        }
                                        return Ok(MobiKind::Kf8);
                                    }
                                }
                            }
                        }
                    }
                    pos += rec_len;
                }
            }
        }
    }

    Ok(MobiKind::Mobi)
}

fn check_special_headers(head: &[u8]) -> Result<(), String> {
    if head.len() >= 8 && &head[..8] == b"\xeaDRMION\xee" {
        return Err("暂不支持受 DRM 保护的电子书".into());
    }
    if head.len() >= 4 && &head[..4] == b"TPZ0" {
        return Err("暂不支持 Topaz 格式的 AZW 文件".into());
    }
    Ok(())
}

#[cfg_attr(not(any(target_os = "android", test)), allow(dead_code))]
fn detect_imported_ext(path: &Path) -> Result<&'static str, String> {
    let mut file = File::open(path).map_err(|e| format!("无法读取文件：{e}"))?;
    let size = file.metadata().map_err(|e| format!("无法读取文件：{e}"))?.len();
    let mut head = [0u8; 68];
    let n = read_prefix(&mut file, &mut head)?;
    check_special_headers(&head[..n])?;
    if n >= 68 && &head[60..68] == b"BOOKMOBI" {
        return Ok(match inspect_mobi(&mut file, size)? {
            MobiKind::Kf8 => "azw3",
            MobiKind::Mobi => "mobi",
        });
    }
    file.seek(SeekFrom::Start(0)).map_err(|e| format!("无法读取文件：{e}"))?;
    if let Ok(mut archive) = ZipArchive::new(BufReader::new(file)) {
        if archive.by_name("META-INF/container.xml").is_ok() {
            return Ok("epub");
        }
    }
    Err("不是有效的电子书文件（仅支持 EPUB、MOBI、AZW3）".into())
}

fn open_any(path: &str) -> Result<(Book, OpenedKind), String> {
    let mut file = File::open(path).map_err(|e| format!("无法读取文件：{e}"))?;
    let size = file.metadata().map_err(|e| format!("无法读取文件：{e}"))?.len();
    let mut head = [0u8; 68];
    let n = read_prefix(&mut file, &mut head)?;
    check_special_headers(&head[..n])?;
    if n >= 68 && &head[60..68] == b"BOOKMOBI" {
        inspect_mobi(&mut file, size)?;
        return Ok((Book::Mobi { file: Mutex::new(file), size }, OpenedKind::Mobi(size)));
    }

    file.seek(SeekFrom::Start(0)).map_err(|e| format!("无法读取文件：{e}"))?;
    let mut archive = ZipArchive::new(BufReader::new(file))
        .map_err(|_| "不是有效的电子书文件（仅支持 EPUB、MOBI、AZW3）".to_string())?;
    let mut index = HashMap::with_capacity(archive.len());
    let mut entries = Vec::with_capacity(archive.len());
    for i in 0..archive.len() {
        let Ok(f) = archive.by_index_raw(i) else { continue };
        if f.is_dir() {
            continue;
        }
        let Ok(name) = f.name().map(|n| n.into_owned()) else { continue };
        entries.push(Entry { name: name.clone(), size: f.size() });
        index.insert(name, i);
    }
    Ok((Book::Zip { archive: Mutex::new(archive), index }, OpenedKind::Epub(entries)))
}

#[tauri::command]
pub async fn open_book(path: String, books: State<'_, Books>) -> Result<Opened, String> {
    let (book, kind) = tauri::async_runtime::spawn_blocking(move || open_any(&path))
        .await
        .map_err(|e| e.to_string())??;
    let id = books.next.fetch_add(1, Ordering::Relaxed) + 1;
    books.map.write().map_err(|e| e.to_string())?.insert(id, Arc::new(book));
    Ok(match kind {
        OpenedKind::Epub(entries) => Opened::Epub { id, entries },
        OpenedKind::Mobi(size) => Opened::Mobi { id, size },
    })
}

#[tauri::command]
pub fn close_book(id: u64, books: State<'_, Books>) {
    if let Ok(mut map) = books.map.write() {
        map.remove(&id);
    }
}

fn respond(responder: UriSchemeResponder, status: StatusCode, body: Vec<u8>, mime: &str) {
    let res = Response::builder()
        .status(status)
        .header(header::CONTENT_TYPE, mime)
        .header(header::ACCESS_CONTROL_ALLOW_ORIGIN, "*")
        .header(header::CACHE_CONTROL, "no-store")
        .body(body)
        .unwrap_or_else(|_| Response::new(Vec::new()));
    responder.respond(res);
}

fn mime_of(name: &str) -> &'static str {
    let ext = Path::new(name)
        .extension()
        .and_then(|e| e.to_str())
        .map(|e| e.to_ascii_lowercase())
        .unwrap_or_default();
    match ext.as_str() {
        "xhtml" | "xht" => "application/xhtml+xml",
        "html" | "htm" => "text/html",
        "css" => "text/css",
        "xml" | "opf" | "ncx" => "application/xml",
        "svg" => "image/svg+xml",
        "png" => "image/png",
        "jpg" | "jpeg" => "image/jpeg",
        "gif" => "image/gif",
        "webp" => "image/webp",
        "avif" => "image/avif",
        "ttf" => "font/ttf",
        "otf" => "font/otf",
        "woff" => "font/woff",
        "woff2" => "font/woff2",
        "mp3" => "audio/mpeg",
        "mp4" | "m4a" => "audio/mp4",
        _ => "application/octet-stream",
    }
}

pub fn protocol<R: Runtime>(
    ctx: UriSchemeContext<'_, R>,
    req: Request<Vec<u8>>,
    responder: UriSchemeResponder,
) {
    let path = req.uri().path().trim_start_matches('/');
    let (id, name) = path.split_once('/').unwrap_or((path, ""));
    let name = percent_decode_str(name).decode_utf8_lossy().into_owned();
    let book = id.parse().ok().and_then(|id| ctx.app_handle().state::<Books>().get(id));
    let Some(book) = book else {
        return respond(responder, StatusCode::NOT_FOUND, Vec::new(), "text/plain");
    };
    tauri::async_runtime::spawn_blocking(move || match book.read(&name) {
        Some((bytes, mime)) => respond(responder, StatusCode::OK, bytes, mime),
        None => respond(responder, StatusCode::NOT_FOUND, Vec::new(), "text/plain"),
    });
}

/// First supported book path among command-line arguments (file association / "Open with").
pub fn book_arg<I: IntoIterator<Item = String>>(args: I) -> Option<String> {
    args.into_iter().skip(1).find(|a| {
        let p = Path::new(a);
        has_supported_ext(p) && p.is_file()
    })
}

// ── Imported books (Android) ────────────────────────────────────────────────

/// Where imported books live. Turn owns everything in here.
fn library_dir<R: Runtime>(app: &AppHandle<R>) -> Result<PathBuf, String> {
    Ok(app.path().app_data_dir().map_err(|e| e.to_string())?.join("books"))
}

#[cfg(target_os = "android")]
/// FNV-1a: a stable content hash, so importing the same book twice reuses one
/// copy (and its reading position).
struct Fnv(u64);

#[cfg(target_os = "android")]
impl Fnv {
    fn new() -> Self {
        Self(0xcbf2_9ce4_8422_2325)
    }
    fn update(&mut self, bytes: &[u8]) {
        for &b in bytes {
            self.0 = (self.0 ^ u64::from(b)).wrapping_mul(0x0100_0000_01b3);
        }
    }
}

#[cfg(target_os = "android")]
fn import<R: Runtime>(app: &AppHandle<R>, uri: &str) -> Result<String, String> {
    use std::io::Write;
    use tauri_plugin_fs::{FilePath, FsExt, OpenOptions};

    let url = tauri::Url::parse(uri).map_err(|e| e.to_string())?;
    let source = match url.scheme() {
        "file" => FilePath::Path(url.to_file_path().map_err(|_| "无效的文件路径".to_string())?),
        _ => FilePath::Url(url),
    };
    let mut opts = OpenOptions::new();
    opts.read(true);
    let mut src = app.fs().open(source, opts).map_err(|e| format!("无法读取文件：{e}"))?;

    let dir = library_dir(app)?;
    std::fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
    static NEXT: AtomicU64 = AtomicU64::new(0);
    let tmp = dir.join(format!(".import-{}", NEXT.fetch_add(1, Ordering::Relaxed)));
    let mut copy = || -> std::io::Result<u64> {
        let mut out = File::create(&tmp)?;
        let mut hash = Fnv::new();
        let mut buf = vec![0; 256 * 1024];
        loop {
            let n = src.read(&mut buf)?;
            if n == 0 {
                break;
            }
            hash.update(&buf[..n]);
            out.write_all(&buf[..n])?;
        }
        out.sync_all()?;
        Ok(hash.0)
    };
    let hash = match copy() {
        Ok(h) => h,
        Err(e) => {
            let _ = std::fs::remove_file(&tmp);
            return Err(format!("无法读取文件：{e}"));
        }
    };

    let ext = match detect_imported_ext(&tmp) {
        Ok(ext) => ext,
        Err(msg) => {
            let _ = std::fs::remove_file(&tmp);
            return Err(msg);
        }
    };

    let dest = dir.join(format!("{hash:016x}.{ext}"));
    if dest.is_file() {
        let _ = std::fs::remove_file(&tmp);
    } else {
        std::fs::rename(&tmp, &dest).map_err(|e| e.to_string())?;
    }
    Ok(dest.to_string_lossy().into_owned())
}

/// Copies a book handed over by the system (`content://` or `file://` URI) into
/// Turn's storage and returns its path.
#[cfg(target_os = "android")]
#[tauri::command]
pub async fn import_book<R: Runtime>(app: AppHandle<R>, uri: String) -> Result<String, String> {
    tauri::async_runtime::spawn_blocking(move || import(&app, &uri))
        .await
        .map_err(|e| e.to_string())?
}

/// Desktop opens files where they are; there is nothing to import.
#[cfg(not(target_os = "android"))]
#[tauri::command]
pub fn import_book(uri: String) -> Result<String, String> {
    Ok(uri)
}

/// Called when a book leaves the bookshelf. Deletes it only if it is Turn's own
/// imported copy; files elsewhere (all of them on desktop) are never touched.
#[tauri::command]
pub fn forget_book<R: Runtime>(app: AppHandle<R>, path: String) -> Result<(), String> {
    let path = Path::new(&path);
    let ours = path.parent() == Some(library_dir(&app)?.as_path()) && has_supported_ext(path);
    if ours {
        match std::fs::remove_file(path) {
            Err(e) if e.kind() != std::io::ErrorKind::NotFound => return Err(e.to_string()),
            _ => {}
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    struct TempFile(PathBuf);

    impl TempFile {
        fn new(name: &str, data: &[u8]) -> Self {
            static COUNTER: AtomicU64 = AtomicU64::new(0);
            let id = COUNTER.fetch_add(1, Ordering::Relaxed);
            let path = std::env::temp_dir().join(format!("turn_books_test_{}_{}_{name}", std::process::id(), id));
            let mut f = File::create(&path).unwrap();
            f.write_all(data).unwrap();
            Self(path)
        }
    }

    impl Drop for TempFile {
        fn drop(&mut self) {
            let _ = std::fs::remove_file(&self.0);
        }
    }

    fn build_mobi_header(compression: u16, encryption: u16, version: u32, boundary: Option<u32>) -> Vec<u8> {
        let mut rec = vec![0u8; 248];
        rec[0..2].copy_from_slice(&compression.to_be_bytes());
        rec[12..14].copy_from_slice(&encryption.to_be_bytes());
        rec[16..20].copy_from_slice(b"MOBI");
        rec[20..24].copy_from_slice(&232u32.to_be_bytes());
        rec[36..40].copy_from_slice(&version.to_be_bytes());
        if let Some(b) = boundary {
            rec[128..132].copy_from_slice(&0x40u32.to_be_bytes());
            rec.extend_from_slice(b"EXTH");
            rec.extend_from_slice(&24u32.to_be_bytes());
            rec.extend_from_slice(&1u32.to_be_bytes());
            rec.extend_from_slice(&121u32.to_be_bytes());
            rec.extend_from_slice(&12u32.to_be_bytes());
            rec.extend_from_slice(&b.to_be_bytes());
        }
        rec
    }

    fn build_pdb(records: &[&[u8]]) -> Vec<u8> {
        let mut out = vec![0u8; 78 + records.len() * 8];
        out[60..68].copy_from_slice(b"BOOKMOBI");
        out[76..78].copy_from_slice(&(records.len() as u16).to_be_bytes());
        let mut offset = out.len() as u32;
        for (i, rec) in records.iter().enumerate() {
            let entry = 78 + i * 8;
            out[entry..entry + 4].copy_from_slice(&offset.to_be_bytes());
            out.extend_from_slice(rec);
            offset += rec.len() as u32;
        }
        out
    }

    #[test]
    fn book_arg_filters_supported_extensions() {
        let epub = TempFile::new("sample.epub", b"");
        let mobi = TempFile::new("sample.MOBI", b"");
        let azw3 = TempFile::new("sample.azw3", b"");
        let azw = TempFile::new("sample.azw", b"");
        let pdf = TempFile::new("sample.pdf", b"");

        assert_eq!(
            book_arg(["turn".into(), pdf.0.to_string_lossy().into(), mobi.0.to_string_lossy().into()]),
            Some(mobi.0.to_string_lossy().into_owned())
        );
        assert_eq!(
            book_arg(["turn".into(), azw3.0.to_string_lossy().into()]),
            Some(azw3.0.to_string_lossy().into_owned())
        );
        assert_eq!(
            book_arg(["turn".into(), azw.0.to_string_lossy().into()]),
            Some(azw.0.to_string_lossy().into_owned())
        );
        assert_eq!(
            book_arg(["turn".into(), epub.0.to_string_lossy().into()]),
            Some(epub.0.to_string_lossy().into_owned())
        );
        assert_eq!(book_arg(["turn".into(), "nonexistent.mobi".into()]), None);
    }

    #[test]
    fn mobi_open_read_and_detect() {
        let rec0 = build_mobi_header(2, 0, 6, None);
        let pdb = build_pdb(&[&rec0, b"<html/>"]);
        let tmp = TempFile::new("book.mobi", &pdb);

        assert_eq!(detect_imported_ext(&tmp.0).unwrap(), "mobi");
        let (book, kind) = open_any(tmp.0.to_str().unwrap()).unwrap();
        assert!(matches!(kind, OpenedKind::Mobi(sz) if sz == pdb.len() as u64));

        let (slice, mime) = book.read("60-68").unwrap();
        assert_eq!(slice, b"BOOKMOBI");
        assert_eq!(mime, "application/octet-stream");

        let (clamped, _) = book.read(&format!("{}-{}", pdb.len() - 4, pdb.len() + 100)).unwrap();
        assert_eq!(clamped.len(), 4);

        let (empty, _) = book.read("4-4").unwrap();
        assert!(empty.is_empty());
        assert!(book.read("8-4").is_none());
    }

    #[test]
    fn kf8_and_drm_detection() {
        let kf8_rec = build_mobi_header(2, 0, 8, None);
        let kf8 = TempFile::new("book.azw3", &build_pdb(&[&kf8_rec, b"<html/>"]));
        assert_eq!(detect_imported_ext(&kf8.0).unwrap(), "azw3");

        let drm_rec = build_mobi_header(2, 2, 6, None);
        let drm = TempFile::new("drm.mobi", &build_pdb(&[&drm_rec, b"enc"]));
        assert_eq!(detect_imported_ext(&drm.0).unwrap_err(), "暂不支持受 DRM 保护的电子书");
        assert!(open_any(drm.0.to_str().unwrap()).is_err());

        let combo_mobi = build_mobi_header(2, 0, 6, Some(1));
        let combo_kf8_drm = build_mobi_header(2, 2, 8, None);
        let combo = TempFile::new("combo.azw3", &build_pdb(&[&combo_mobi, &combo_kf8_drm]));
        assert_eq!(detect_imported_ext(&combo.0).unwrap_err(), "暂不支持受 DRM 保护的电子书");

        let tpz = TempFile::new("book.azw", b"TPZ0rest");
        assert_eq!(detect_imported_ext(&tpz.0).unwrap_err(), "暂不支持 Topaz 格式的 AZW 文件");

        let bad = TempFile::new("bad.mobi", b"not a book");
        assert!(detect_imported_ext(&bad.0).is_err());
    }

    #[test]
    fn epub_detection_and_open() {
        let epub = Path::new(env!("CARGO_MANIFEST_DIR")).join("../test-books/test.epub");
        if epub.is_file() {
            assert_eq!(detect_imported_ext(&epub).unwrap(), "epub");
            let (_, kind) = open_any(epub.to_str().unwrap()).unwrap();
            assert!(matches!(kind, OpenedKind::Epub(entries) if !entries.is_empty()));
        }
    }
}
