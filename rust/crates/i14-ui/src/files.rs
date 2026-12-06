//! Read-only directory browser and bounded text previews for the device UI.

use std::fs::{self, OpenOptions};
use std::io::{self, Read};
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};

use crate::app::BAR_H;
use crate::canvas::Canvas;
use crate::font::Font;
use crate::input::Gesture;
use crate::widgets::{self as w, rect, Button, Item, ListView, Rect};

pub const MAX_DIR_ENTRIES: usize = 2000;
pub const MAX_VIEW_BYTES: usize = 256 * 1024;
pub const SHORTCUTS: &[(&str, &str)] = &[
    ("Data", "/mnt/data/media/0/i14-linux"),
    ("Etc", "/etc"),
    ("Logs", "/var/log"),
    ("Root", "/root"),
    ("/", "/"),
];

#[derive(Debug)]
pub struct FileEntry {
    pub name: String,
    pub path: PathBuf,
    pub is_dir: bool,
    pub is_symlink: bool,
    pub size: u64,
    pub mode: u32,
}

pub fn read_dir_sorted(dir: &Path) -> io::Result<Vec<FileEntry>> {
    directory_listing(dir).map(|(entries, _)| entries)
}

fn directory_listing(dir: &Path) -> io::Result<(Vec<FileEntry>, bool)> {
    let mut entries = Vec::new();
    let mut iter = fs::read_dir(dir)?;
    for entry in iter.by_ref().take(MAX_DIR_ENTRIES) {
        let entry = entry?;
        let path = entry.path();
        let meta = match fs::symlink_metadata(&path) {
            Ok(meta) => meta,
            Err(e) if e.kind() == io::ErrorKind::NotFound => continue,
            Err(e) => return Err(e),
        };
        let is_symlink = meta.is_symlink();
        entries.push(FileEntry {
            name: entry.file_name().to_string_lossy().into_owned(),
            is_dir: meta.is_dir(),
            is_symlink,
            path,
            size: meta.len(),
            mode: meta.mode(),
        });
    }
    entries.sort_by_cached_key(|e| (!e.is_dir, e.name.to_lowercase(), e.path.clone()));
    Ok((entries, iter.next().transpose()?.is_some()))
}

pub fn format_size(size: u64) -> String {
    for (factor, unit) in [(1 << 30, "GB"), (1 << 20, "MB"), (1 << 10, "KB")] {
        if size >= factor {
            return format!("{:.1} {unit}", size as f64 / factor as f64);
        }
    }
    format!("{size} B")
}

pub fn format_mode(mode: u32) -> String {
    let mut out = String::with_capacity(9);
    for (shift, special, marker) in [(6, 0o4000, 's'), (3, 0o2000, 's'), (0, 0o1000, 't')] {
        let bits = mode >> shift;
        out.push(if bits & 4 != 0 { 'r' } else { '-' });
        out.push(if bits & 2 != 0 { 'w' } else { '-' });
        out.push(match (bits & 1 != 0, mode & special != 0) {
            (true, true) => marker,
            (false, true) => marker.to_ascii_uppercase(),
            (true, false) => 'x',
            (false, false) => '-',
        });
    }
    out
}

fn error_text(e: io::Error) -> &'static str {
    match e.kind() {
        io::ErrorKind::NotFound => "Bestand of map niet gevonden",
        io::ErrorKind::PermissionDenied => "Geen toestemming om dit te lezen",
        _ => "Lezen mislukt",
    }
}

#[derive(Debug)]
pub struct TextPreview {
    pub lines: Vec<String>,
    pub size: u64,
    pub truncated: bool,
}

const BATTERY_COMMAND: &str = "/proc/mtk_battery_cmd/current_cmd";

pub(crate) fn open_regular(path: &Path) -> io::Result<fs::File> {
    open_regular_except(path, Path::new(BATTERY_COMMAND))
}

fn open_regular_except(path: &Path, forbidden: &Path) -> io::Result<fs::File> {
    let blocked = || {
        io::Error::new(
            io::ErrorKind::PermissionDenied,
            "Dit bestand beïnvloedt het opladen en kan niet worden gelezen",
        )
    };
    if path == forbidden {
        return Err(blocked());
    }
    let file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NONBLOCK | libc::O_NOFOLLOW | libc::O_NOCTTY)
        .open(path)?;
    let opened = file.metadata()?;
    if !opened.is_file() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "Alleen gewone bestanden kunnen worden geopend",
        ));
    }
    match fs::metadata(forbidden) {
        Ok(m) if m.dev() == opened.dev() && m.ino() == opened.ino() => return Err(blocked()),
        Err(e) if e.kind() != io::ErrorKind::NotFound => return Err(e),
        _ => {}
    }
    Ok(file)
}

pub fn read_text_preview(path: &Path, max_bytes: usize) -> Result<TextPreview, String> {
    let path = path.canonicalize().map_err(error_text)?;
    let meta = fs::metadata(&path).map_err(error_text)?;
    if !meta.is_file() {
        return Err("Alleen gewone bestanden kunnen worden geopend".into());
    }
    let file = open_regular(&path).map_err(|e| {
        if e.raw_os_error().is_some() {
            error_text(e).to_owned()
        } else {
            e.to_string()
        }
    })?;
    let opened = file.metadata().map_err(error_text)?;
    if opened.dev() != meta.dev() || opened.ino() != meta.ino() {
        return Err("Bestand is gewijzigd. Open het opnieuw.".into());
    }
    let mut bytes = Vec::new();
    file.take((max_bytes as u64).saturating_add(1))
        .read_to_end(&mut bytes)
        .map_err(error_text)?;
    let truncated = bytes.len() > max_bytes;
    bytes.truncate(max_bytes);
    let sample = &bytes[..bytes.len().min(4096)];
    let controls = sample
        .iter()
        .filter(|&&b| b.is_ascii_control() && !matches!(b, b'\n' | b'\r' | b'\t'))
        .count();
    if sample.contains(&0) || controls * 10 > sample.len() {
        return Err("Binair bestand (niet als tekst weer te geven)".into());
    }
    // A byte limit can fall in the middle of the final UTF-8 character.
    if truncated {
        if let Err(e) = std::str::from_utf8(&bytes) {
            if e.error_len().is_none() {
                bytes.truncate(e.valid_up_to());
            }
        }
    }
    Ok(TextPreview {
        lines: String::from_utf8_lossy(&bytes)
            .lines()
            .map(str::to_owned)
            .collect(),
        size: opened.len(),
        truncated,
    })
}

// Each visual row refers back to its source line. Wrapping is cached across drags.
struct Row {
    line: usize,
    start: usize,
    end: usize,
}

struct Viewer {
    name: String,
    preview: TextPreview,
    rows: Vec<Row>,
    columns: usize,
    scale: usize,
    offset: i32,
    max_offset: i32,
    drag: Option<(i32, i32)>,
}

impl Viewer {
    fn new(name: String, mut preview: TextPreview) -> Self {
        for line in &mut preview.lines {
            if line.contains('\t') {
                *line = line.replace('\t', "    ");
            }
        }
        Self {
            name,
            preview,
            rows: Vec::new(),
            columns: 0,
            scale: 1,
            offset: 0,
            max_offset: 0,
            drag: None,
        }
    }

    fn reflow(&mut self, columns: usize) {
        if columns == self.columns {
            return;
        }
        self.columns = columns;
        self.rows.clear();
        for (line, text) in self.preview.lines.iter().enumerate() {
            let mut start = 0;
            loop {
                let tail = &text[start..];
                let mut word_end = None;
                let mut len = tail.len();
                for (col, (idx, ch)) in tail.char_indices().enumerate() {
                    if col == columns {
                        len = word_end.unwrap_or(idx);
                        break;
                    }
                    if ch.is_whitespace() {
                        word_end = Some(idx + ch.len_utf8());
                    }
                }
                self.rows.push(Row {
                    line,
                    start,
                    end: start + len,
                });
                start += len;
                if start == text.len() {
                    break;
                }
            }
        }
    }

    fn draw(&mut self, c: &mut Canvas, area: Rect, font: &Font) {
        let cw = (font.w * self.scale).max(1) as i32;
        let step = (font.h * self.scale) as i32 + 4;
        let digits = self.preview.lines.len().max(1).to_string().len();
        let x = area.x + 8;
        let body = x + (digits as i32 + 1) * cw;
        self.reflow(((area.x + area.w - body - 4) / cw).max(1) as usize);
        self.max_offset = (self.rows.len() as i32 * step - area.h).max(0);
        self.offset = self.offset.clamp(0, self.max_offset);
        let first = ((self.offset + step - 1) / step) as usize;
        let mut y = area.y + first as i32 * step - self.offset;
        for row in self.rows.iter().skip(first) {
            if y + step - 4 > area.y + area.h {
                break;
            }
            if row.start == 0 {
                c.text(
                    x,
                    y,
                    &format!("{:>digits$}", row.line + 1),
                    font,
                    w::DIM,
                    w::BG,
                    self.scale,
                    None,
                );
            }
            c.text(
                body,
                y,
                &self.preview.lines[row.line][row.start..row.end],
                font,
                w::FG,
                w::BG,
                self.scale,
                None,
            );
            y += step;
        }
    }

    fn touch(&mut self, ev: Gesture, area: Rect) -> bool {
        match ev {
            Gesture::Down(x, y) if area.contains(x, y) => {
                self.drag = Some((y, self.offset));
                true
            }
            Gesture::Move(_, y) => {
                let Some((start, offset)) = self.drag else {
                    return false;
                };
                self.offset = offset
                    .saturating_add(start.saturating_sub(y))
                    .clamp(0, self.max_offset);
                true
            }
            Gesture::Up(..) => self.drag.take().is_some(),
            _ => false,
        }
    }
}

pub struct FilesPage {
    width: i32,
    height: i32,
    dir: PathBuf,
    shortcuts: Vec<(String, PathBuf)>,
    buttons: Vec<Button>,
    list: ListView,
    entries: Vec<FileEntry>,
    notice: String,
    viewer: Option<Viewer>,
}

impl FilesPage {
    pub fn new(width: i32, height: i32, start_dir: PathBuf) -> Self {
        Self::with_shortcuts(
            width,
            height,
            start_dir,
            SHORTCUTS
                .iter()
                .map(|&(s, p)| (s.to_owned(), PathBuf::from(p)))
                .collect(),
        )
    }

    pub fn with_shortcuts(
        width: i32,
        height: i32,
        start_dir: PathBuf,
        shortcuts: Vec<(String, PathBuf)>,
    ) -> Self {
        let mut page = Self {
            width,
            height,
            dir: start_dir,
            shortcuts,
            buttons: Vec::new(),
            list: ListView::new(rect(0, 0, 0, 0)),
            entries: Vec::new(),
            notice: String::new(),
            viewer: None,
        };
        page.resize(width, height);
        page.refresh();
        page
    }

    pub fn resize(&mut self, w: i32, h: i32) {
        self.width = w;
        self.height = h;
        let labels: Vec<&str> = if let Some(v) = &self.viewer {
            vec![
                "Terug naar map",
                if v.scale == 1 { "Groot" } else { "Klein" },
                "Einde",
            ]
        } else {
            std::iter::once("Omhoog")
                .chain(self.shortcuts.iter().map(|s| s.0.as_str()))
                .chain(["Vernieuw"])
                .collect()
        };
        let cols = if self.in_viewer() {
            3
        } else {
            (w / 140).clamp(1, 4) as usize
        };
        let rows = labels.len().div_ceil(cols) as i32;
        let top = BAR_H + 84;
        let button_h = ((h - top) / (rows + 1)).clamp(1, 72);
        self.buttons = labels
            .into_iter()
            .enumerate()
            .map(|(i, label)| {
                let col = (i % cols) as i32;
                let x = w * col / cols as i32;
                let end = w * (col + 1) / cols as i32;
                Button::new(
                    rect(
                        x + 2,
                        top + (i / cols) as i32 * button_h,
                        (end - x - 4).max(0),
                        (button_h - 4).max(0),
                    ),
                    label,
                )
            })
            .collect();
        let y = top + rows * button_h;
        self.list.rect = rect(0, y, w, (h - y).max(0));
        self.list.start = None;
        self.list.pressed = None;
        if let Some(v) = &mut self.viewer {
            v.drag = None;
        } else {
            let max = (self.list.items.len() as i32 * self.list.row_h - self.list.rect.h).max(0);
            self.list.offset = self.list.offset.min(max);
        }
    }

    pub fn refresh(&mut self) {
        match directory_listing(&self.dir) {
            Ok((entries, truncated)) => {
                self.notice = if truncated {
                    format!("Map ingekort tot {MAX_DIR_ENTRIES} items")
                } else {
                    String::new()
                };
                self.list.set_items(
                    entries
                        .iter()
                        .map(|e| Item {
                            text: format!("{}{}", e.name, if e.is_dir { "/" } else { "" }),
                            sub: format!(
                                "{}  {}{}",
                                format_size(e.size),
                                format_mode(e.mode),
                                if e.is_symlink { "  verwijzing" } else { "" }
                            ),
                            color: if e.is_dir { w::ACCENT } else { w::FG },
                        })
                        .collect(),
                );
                self.entries = entries;
            }
            Err(e) => {
                self.notice = error_text(e).into();
                self.entries.clear();
                self.list.set_items(Vec::new());
            }
        }
    }

    pub fn in_viewer(&self) -> bool {
        self.viewer.is_some()
    }

    pub fn back_from_viewer(&mut self) -> bool {
        if self.viewer.take().is_none() {
            return false;
        }
        self.resize(self.width, self.height);
        true
    }

    fn enter(&mut self, path: PathBuf) {
        self.dir = path;
        self.list.offset = 0;
        self.refresh();
    }

    fn button(&mut self, i: usize) {
        if let Some(v) = &mut self.viewer {
            match i {
                0 => {
                    self.back_from_viewer();
                }
                1 => {
                    v.scale = 3 - v.scale;
                    self.resize(self.width, self.height);
                }
                _ => v.offset = i32::MAX, // Clamped to the current layout during draw.
            }
        } else if i == 0 {
            if let Some(parent) = self.dir.parent() {
                self.enter(parent.to_owned());
            }
        } else if let Some((_, path)) = self.shortcuts.get(i - 1) {
            self.enter(path.clone());
        } else {
            self.refresh();
        }
    }

    pub fn touch(&mut self, ev: Gesture) -> bool {
        for (i, b) in self.buttons.iter_mut().enumerate() {
            let (handled, clicked) = b.touch(ev);
            if clicked {
                self.button(i);
                return true;
            }
            if handled {
                return true;
            }
        }
        if let Some(v) = &mut self.viewer {
            return v.touch(ev, self.list.rect);
        }
        let (handled, row) = self.list.touch(ev);
        if let Some(i) = row {
            let entry = &self.entries[i];
            if entry.is_dir || (entry.is_symlink && entry.path.is_dir()) {
                self.enter(entry.path.clone());
            } else {
                match read_text_preview(&entry.path, MAX_VIEW_BYTES) {
                    Ok(preview) => {
                        self.viewer = Some(Viewer::new(entry.name.clone(), preview));
                        self.resize(self.width, self.height);
                    }
                    Err(msg) => self.notice = msg,
                }
            }
        }
        handled
    }

    pub fn draw(&mut self, c: &mut Canvas, mid: &Font, small: &Font, term: &Font) {
        c.fill(0, BAR_H, self.width, self.height - BAR_H, w::BG);
        if let Some(v) = &mut self.viewer {
            c.text(12, BAR_H + 6, &v.name, mid, w::ACCENT, w::BG, 1, None);
            let mut info = format_size(v.preview.size);
            if v.preview.truncated {
                info.push_str("  Alleen de eerste 256 KB");
            }
            c.text(12, BAR_H + 46, &info, small, w::DIM, w::BG, 1, None);
            v.draw(c, self.list.rect, term);
        } else {
            c.text(
                12,
                BAR_H + 6,
                &self.dir.to_string_lossy(),
                mid,
                w::ACCENT,
                w::BG,
                1,
                None,
            );
            c.text(
                12,
                BAR_H + 46,
                &self.notice,
                small,
                w::YELLOW,
                w::BG,
                1,
                None,
            );
            self.list.draw(c, mid, small);
        }
        for b in &self.buttons {
            b.draw(c, small);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;
    use std::os::unix::fs::{symlink, PermissionsExt};
    use std::sync::atomic::{AtomicUsize, Ordering};

    struct TempDir(PathBuf);
    impl TempDir {
        fn new() -> Self {
            static NEXT: AtomicUsize = AtomicUsize::new(0);
            let path = std::env::temp_dir().join(format!(
                "i14-files-{}-{}",
                std::process::id(),
                NEXT.fetch_add(1, Ordering::Relaxed)
            ));
            fs::create_dir(&path).unwrap();
            Self(path)
        }
    }
    impl Drop for TempDir {
        fn drop(&mut self) {
            fs::remove_dir_all(&self.0).unwrap();
        }
    }

    #[test]
    fn sorted_entries_include_directory_file_and_broken_links() {
        let d = TempDir::new();
        for name in ["zolder", "Berging"] {
            fs::create_dir(d.0.join(name)).unwrap();
        }
        for name in ["appel", "Bon"] {
            fs::write(d.0.join(name), "abc").unwrap();
        }
        for (link, target) in [("map", "zolder"), ("kopie", "Bon"), ("stuk", "weg")] {
            symlink(target, d.0.join(link)).unwrap();
        }
        let entries = read_dir_sorted(&d.0).unwrap();
        assert_eq!(
            entries.iter().map(|e| e.name.as_str()).collect::<Vec<_>>(),
            ["Berging", "zolder", "appel", "Bon", "kopie", "map", "stuk"]
        );
        assert!(entries[5].is_symlink && !entries[5].is_dir);
        assert!(entries[6].is_symlink && !entries[6].is_dir);
        assert_eq!(entries[3].size, 3);
        assert_eq!(
            read_text_preview(&entries[4].path, 16).unwrap().lines,
            ["abc"]
        );
        assert!(read_text_preview(&entries[6].path, 16).is_err());
    }

    #[test]
    fn directory_limit_only_warns_when_entries_were_omitted() {
        let dir = TempDir::new();
        for i in 0..MAX_DIR_ENTRIES {
            fs::File::create(dir.0.join(i.to_string())).unwrap();
        }
        let mut page = FilesPage::new(400, 600, dir.0.clone());
        assert_eq!(page.entries.len(), MAX_DIR_ENTRIES);
        assert!(page.notice.is_empty());
        fs::File::create(dir.0.join("extra")).unwrap();
        page.refresh();
        assert_eq!(page.entries.len(), MAX_DIR_ENTRIES);
        assert!(page.notice.contains("2000"));
    }

    #[test]
    fn protected_inode_is_rejected_through_a_hard_link() {
        let dir = TempDir::new();
        let forbidden = dir.0.join("command");
        let alias = dir.0.join("alias");
        fs::write(&forbidden, "fixture").unwrap();
        fs::hard_link(&forbidden, &alias).unwrap();
        for path in [&forbidden, &alias] {
            assert_eq!(
                open_regular_except(path, &forbidden).unwrap_err().kind(),
                io::ErrorKind::PermissionDenied
            );
        }
    }

    #[test]
    fn sizes_and_permissions() {
        assert_eq!(format_size(512), "512 B");
        assert_eq!(format_size(12700), "12.4 KB");
        assert_eq!(format_size(3250586), "3.1 MB");
        assert_eq!(format_size(1288490189), "1.2 GB");
        assert_eq!(format_mode(0o40755), "rwxr-xr-x");
        assert_eq!(format_mode(0o7644), "rwSr-Sr-T");
        assert_eq!(format_mode(0o1777), "rwxrwxrwt");
    }

    #[test]
    fn preview_caps_reads_and_handles_newlines_and_split_utf8() {
        let d = TempDir::new();
        let path = d.0.join("tekst");
        fs::write(&path, "één\r\n\nAéB").unwrap();
        let all = read_text_preview(&path, 12).unwrap();
        assert_eq!(all.lines, ["één", "", "AéB"]);
        assert!(!all.truncated);
        let short = read_text_preview(&path, 10).unwrap();
        assert_eq!(short.lines, ["één", "", "A"]);
        assert!(short.truncated);
        let mut f = fs::File::create(&path).unwrap();
        f.write_all(b"123456789").unwrap();
        f.set_len(3 << 30).unwrap();
        let short = read_text_preview(&path, 8).unwrap();
        assert_eq!(short.size, 3 << 30);
        assert_eq!(short.lines, ["12345678"]);
        assert!(short.truncated);
        assert!(read_text_preview(&path, 0).unwrap().lines.is_empty());
    }

    #[test]
    fn binary_missing_denied_and_special_files() {
        let d = TempDir::new();
        let path = d.0.join("bestand");
        assert!(read_text_preview(&path, 128)
            .unwrap_err()
            .contains("niet gevonden"));
        for data in [b"a\0b".as_slice(), &[1, 2, 3, 4]] {
            fs::write(&path, data).unwrap();
            assert_eq!(
                read_text_preview(&path, 128).unwrap_err(),
                "Binair bestand (niet als tekst weer te geven)"
            );
        }
        fs::set_permissions(&path, fs::Permissions::from_mode(0o000)).unwrap();
        // Root can still read a mode-000 file.
        if fs::File::open(&path).is_err() {
            assert_eq!(
                read_text_preview(&path, 128).unwrap_err(),
                "Geen toestemming om dit te lezen"
            );
        }
        for special in [d.0.as_path(), Path::new("/dev/zero")] {
            assert!(read_text_preview(special, 128)
                .unwrap_err()
                .contains("gewone bestanden"));
        }
        let fifo = d.0.join("pijp");
        let c_path = std::ffi::CString::new(fifo.as_os_str().as_encoded_bytes()).unwrap();
        // SAFETY: c_path is a valid NUL-terminated path in our temporary directory.
        assert_eq!(unsafe { libc::mkfifo(c_path.as_ptr(), 0o600) }, 0);
        symlink(&fifo, d.0.join("link")).unwrap();
        for p in [fifo, d.0.join("link")] {
            assert!(read_text_preview(&p, 128)
                .unwrap_err()
                .contains("gewone bestanden"));
        }
    }

    #[test]
    fn soft_wrap_preserves_words_utf8_and_blank_lines() {
        let mut v = Viewer::new(
            "tekst".into(),
            TextPreview {
                size: 0,
                truncated: false,
                lines: vec!["a éé langwoord".into(), "".into()],
            },
        );
        v.reflow(4);
        let rows = v
            .rows
            .iter()
            .map(|r| &v.preview.lines[r.line][r.start..r.end])
            .collect::<Vec<_>>();
        assert_eq!(rows, ["a ", "éé ", "lang", "woor", "d", ""]);
    }

    fn tap(page: &mut FilesPage, x: i32, y: i32) {
        assert!(page.touch(Gesture::Down(x, y)));
        assert!(page.touch(Gesture::Up(x, y)));
    }
    fn press(page: &mut FilesPage, label: &str) {
        let r = page.buttons.iter().find(|b| b.label == label).unwrap().rect;
        tap(page, r.x + r.w / 2, r.y + r.h / 2);
    }

    #[test]
    fn navigate_render_scroll_zoom_and_return() {
        let d = TempDir::new();
        let sub = d.0.join("map");
        fs::create_dir(&sub).unwrap();
        fs::write(sub.join("log"), "regel met tekst\n".repeat(900)).unwrap();
        let mut p =
            FilesPage::with_shortcuts(720, 1600, d.0.clone(), vec![("Logs".into(), sub.clone())]);
        let font = Font::parse(&crate::font::tests::tiny()).unwrap();
        let mut c = Canvas::new(720, 1600, None);
        p.draw(&mut c, &font, &font, &font);
        assert_eq!(c.pixel(20, p.list.rect.y + 14), w::ACCENT);
        assert_eq!(c.pixel(20, BAR_H - 1), [0; 3]);
        let y = p.list.rect.y + 25;
        tap(&mut p, 20, y);
        assert_eq!(p.dir, sub);
        tap(&mut p, 20, y);
        assert!(p.in_viewer());
        p.draw(&mut c, &font, &font, &font);
        let area = p.list.rect;
        assert_eq!(c.pixel(8, area.y), w::DIM);
        assert_eq!(c.pixel(8 + 4 * 8, area.y), w::FG);
        assert!(p.touch(Gesture::Down(20, area.y + 240)));
        assert!(p.touch(Gesture::Move(20, area.y + 40)));
        assert!(p.touch(Gesture::Up(20, area.y + 40)));
        assert_eq!(p.viewer.as_ref().unwrap().offset, 200);
        press(&mut p, "Groot");
        p.resize(480, 800);
        press(&mut p, "Einde");
        p.draw(&mut c, &font, &font, &font);
        let v = p.viewer.as_ref().unwrap();
        assert!(v.max_offset > 200);
        assert_eq!(v.offset, v.max_offset);
        assert_eq!(v.scale, 2);
        press(&mut p, "Klein");
        press(&mut p, "Terug naar map");
        assert!(!p.in_viewer());
        assert_eq!(p.dir, sub);
        press(&mut p, "Omhoog");
        assert_eq!(p.dir, d.0);
        press(&mut p, "Logs");
        fs::write(sub.join("nieuw"), "").unwrap();
        press(&mut p, "Vernieuw");
        assert_eq!(p.list.items.len(), 2);
        assert!(!p.back_from_viewer());
    }
}
