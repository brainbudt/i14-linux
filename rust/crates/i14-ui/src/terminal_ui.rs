//! State and touch controls for the framebuffer terminal.

use std::{io, path::Path};

use crate::{
    canvas::Canvas,
    font::Font,
    input::{Gesture, Key, KeyName, KEY_VOLUMEDOWN, KEY_VOLUMEUP},
    term::Session,
    vt::{Cell, Vt},
    widgets::{rect, Button, Rect},
};

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum FontZoom {
    Compact,
    #[default]
    Normal,
    Large,
}

impl FontZoom {
    pub fn cycle(self) -> Self {
        match self {
            Self::Compact => Self::Normal,
            Self::Normal => Self::Large,
            Self::Large => Self::Compact,
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Compact => "S",
            Self::Normal => "M",
            Self::Large => "L",
        }
    }
}

pub struct TermFonts {
    compact: Option<Font>,
    normal: Font,
    large: Option<Font>,
    zoom: FontZoom,
}

impl From<Font> for TermFonts {
    fn from(normal: Font) -> Self {
        Self {
            normal,
            compact: None,
            large: None,
            zoom: FontZoom::Normal,
        }
    }
}

impl TermFonts {
    pub fn load(normal: Font, directory: &Path) -> Self {
        Self {
            compact: Font::open(directory.join("ter-116n.psf.gz")).ok(),
            normal,
            large: Font::open(directory.join("ter-124b.psf.gz"))
                .or_else(|_| Font::open(directory.join("ter-124n.psf.gz")))
                .ok(),
            zoom: FontZoom::Normal,
        }
    }

    pub fn zoom(&self) -> FontZoom {
        self.zoom
    }

    pub fn current(&self) -> &Font {
        match self.zoom {
            FontZoom::Compact => self.compact.as_ref().unwrap_or(&self.normal),
            FontZoom::Normal => &self.normal,
            FontZoom::Large => self.large.as_ref().unwrap_or(&self.normal),
        }
    }

    /// Skip unavailable sizes so the label always matches the selected font.
    pub fn cycle(&mut self) -> FontZoom {
        loop {
            self.zoom = self.zoom.cycle();
            match self.zoom {
                FontZoom::Compact if self.compact.is_none() => continue,
                FontZoom::Large if self.large.is_none() => continue,
                _ => return self.zoom,
            }
        }
    }

    pub fn label(&self) -> &'static str {
        self.zoom.label()
    }
}

pub const MAX_TABS: usize = 4;

pub struct Tab {
    pub session: Session,
    pub title: String,
    pub back: usize,
}

impl Tab {
    pub fn alive(&self) -> bool {
        self.session.alive()
    }
}

#[derive(Default)]
pub struct TabManager {
    tabs: Vec<Tab>,
    active: usize,
    serial: usize,
}

impl TabManager {
    pub fn active_index(&self) -> Option<usize> {
        self.active().map(|_| self.active)
    }

    pub fn count(&self) -> usize {
        self.tabs.len()
    }

    pub fn active(&self) -> Option<&Tab> {
        self.tabs.get(self.active)
    }

    pub fn active_mut(&mut self) -> Option<&mut Tab> {
        self.tabs.get_mut(self.active)
    }

    /// Returns false when full. A failed shell launch leaves an ended tab,
    /// matching the terminal page's existing restart behavior.
    pub fn new_tab(&mut self, cols: usize, rows: usize) -> bool {
        if self.count() == MAX_TABS {
            return false;
        }
        self.serial += 1;
        self.active = self.count();
        self.tabs.push(Tab {
            session: Session::new(cols.max(1), rows.max(1), None, None),
            title: format!("#{}", self.serial),
            back: 0,
        });
        true
    }

    pub fn close_active(&mut self) {
        if self.active().is_some() {
            self.tabs.remove(self.active).session.close();
            self.active = self.active.min(self.count().saturating_sub(1));
        }
    }

    pub fn switch(&mut self, idx: usize) -> bool {
        if idx >= self.count() {
            return false;
        }
        self.active = idx;
        true
    }

    pub fn resize_all(&mut self, cols: usize, rows: usize) {
        for tab in &mut self.tabs {
            tab.session.set_size(cols.max(1), rows.max(1));
            tab.back = tab.back.min(tab.session.vt.scrollback.len());
        }
    }

    pub fn all_fds(&self) -> Vec<i32> {
        self.tabs.iter().filter_map(|t| t.session.fd()).collect()
    }

    /// Dispatch to the owning tab (even in the background). Returns whether
    /// the fd still belongs to a live shell after the read.
    pub fn read_fd(&mut self, fd: i32) -> io::Result<bool> {
        let Some(tab) = self.tabs.iter_mut().find(|t| t.session.fd() == Some(fd)) else {
            return Ok(false);
        };
        tab.session.read().inspect_err(|_| tab.session.close())
    }

    pub fn poll_exited(&mut self) -> bool {
        let mut changed = false;
        for tab in &mut self.tabs {
            changed |= tab.session.poll_exited();
        }
        changed
    }

    pub fn close_all(&mut self) {
        for mut tab in self.tabs.drain(..) {
            tab.session.close();
        }
        self.active = 0;
    }
}

impl Drop for TabManager {
    fn drop(&mut self) {
        self.close_all();
    }
}

const MAX_PASTE_BYTES: usize = 4096;

#[derive(Default)]
pub struct Clipboard {
    text: String,
}

impl Clipboard {
    fn trimmed(line: &[Cell]) -> Option<String> {
        let text: String = line.iter().map(|c| c.ch).collect();
        let text = text.trim();
        (!text.is_empty()).then(|| text.to_owned())
    }

    /// An empty selection leaves the previous clipboard available.
    pub fn copy_line(&mut self, vt: &Vt, back: usize, row: usize) -> Option<String> {
        let text = Self::trimmed(vt.view(back).get(row)?)?;
        self.text.clone_from(&text);
        Some(text)
    }

    pub fn copy_last_line(&mut self, vt: &Vt) -> Option<String> {
        // Fullscreen programs have no visible main-screen scrollback.
        let history = if vt.alt.is_some() {
            &[][..]
        } else {
            &vt.scrollback[..]
        };
        let text = history
            .iter()
            .chain(vt.screen())
            .rev()
            .find_map(|line| Self::trimmed(line))?;
        self.text.clone_from(&text);
        Some(text)
    }

    /// Normalize CRLF and LF to a single Enter. Strip other control characters
    /// and stop at a UTF-8 boundary before exceeding the PTY input budget.
    pub fn paste_bytes(&self) -> Vec<u8> {
        let mut out = Vec::new();
        let mut chars = self.text.chars().peekable();
        while let Some(ch) = chars.next() {
            let ch = match ch {
                '\r' => {
                    chars.next_if_eq(&'\n');
                    '\r'
                }
                '\n' => '\r',
                ch if ch.is_control() => continue,
                ch => ch,
            };
            if out.len() + ch.len_utf8() > MAX_PASTE_BYTES {
                break;
            }
            out.extend_from_slice(ch.encode_utf8(&mut [0; 4]).as_bytes());
        }
        out
    }
}

pub struct Snippet {
    pub label: &'static str,
    pub bytes: &'static [u8],
}

pub const SNIPPETS: [Snippet; 8] = [
    Snippet {
        label: "^C",
        bytes: b"\x03",
    },
    Snippet {
        label: "Wis",
        bytes: b"clear\r",
    },
    Snippet {
        label: "Diensten",
        bytes: b"rc-status\r",
    },
    Snippet {
        label: "Kernellog",
        bytes: b"dmesg | tail -n 30\r",
    },
    Snippet {
        label: "IP-adressen",
        bytes: b"ip -4 a\r",
    },
    Snippet {
        label: "Schijven",
        bytes: b"df -h\r",
    },
    Snippet {
        label: "Geheugen",
        bytes: b"free -m\r",
    },
    Snippet {
        label: "DNS-status",
        bytes: b"unbound-control status\r",
    },
];

/// Both strips use the same rectangles and press/release handling for drawing
/// and input. Dividing at cell boundaries also distributes leftover pixels.
fn button_cell(area: Rect, index: usize, cols: i32, rows: i32, label: &str) -> Button {
    let col = index as i32 % cols;
    let row = index as i32 / cols;
    let x = col * area.w / cols;
    let y = row * area.h / rows;
    Button::new(
        rect(
            area.x + x,
            area.y + y,
            (col + 1) * area.w / cols - x,
            (row + 1) * area.h / rows - y,
        ),
        label,
    )
}

fn clicked(buttons: &mut [Button], ev: Gesture) -> Option<usize> {
    let mut hit = None;
    for (i, button) in buttons.iter_mut().enumerate() {
        if button.touch(ev).1 {
            hit = Some(i);
        }
    }
    hit
}

pub struct SnippetBar {
    buttons: [Button; SNIPPETS.len()],
}

impl SnippetBar {
    pub fn new(area: Rect) -> Self {
        Self {
            buttons: std::array::from_fn(|i| button_cell(area, i, 4, 2, SNIPPETS[i].label)),
        }
    }

    pub fn draw(&self, canvas: &mut Canvas, font: &Font) {
        for button in &self.buttons {
            button.draw(canvas, font);
        }
    }

    pub fn touch(&mut self, ev: Gesture) -> Option<&'static [u8]> {
        clicked(&mut self.buttons, ev).map(|i| SNIPPETS[i].bytes)
    }

    pub fn cancel_input(&mut self) {
        for button in &mut self.buttons {
            button.pressed = false;
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VolumeAction {
    HistoryUp,
    HistoryDown,
}

impl VolumeAction {
    pub fn key(self) -> Key {
        Key::plain(KeyName::Named(match self {
            Self::HistoryUp => "up",
            Self::HistoryDown => "down",
        }))
    }
}

pub fn map_volume_key(code: u16, pressed: bool) -> Option<VolumeAction> {
    match (pressed, code) {
        (true, KEY_VOLUMEUP) => Some(VolumeAction::HistoryUp),
        (true, KEY_VOLUMEDOWN) => Some(VolumeAction::HistoryDown),
        _ => None,
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ToolbarAction {
    Tabs,
    NewTab,
    Zoom,
    Rotate,
    Copy,
    Paste,
    Snippets,
    Keyboard,
}

const TOOLBAR: [(ToolbarAction, &str); 8] = [
    (ToolbarAction::Tabs, "Tabs"),
    (ToolbarAction::NewTab, "+"),
    (ToolbarAction::Zoom, "Zoom M"),
    (ToolbarAction::Rotate, "Draai 90°"),
    (ToolbarAction::Copy, "Kopieer"),
    (ToolbarAction::Paste, "Plak"),
    (ToolbarAction::Snippets, "Snippets"),
    (ToolbarAction::Keyboard, "Verberg"),
];

pub struct TermToolbar {
    buttons: [Button; TOOLBAR.len()],
}

impl TermToolbar {
    pub fn new(area: Rect) -> Self {
        Self {
            buttons: std::array::from_fn(|i| {
                button_cell(area, i, TOOLBAR.len() as i32, 1, TOOLBAR[i].1)
            }),
        }
    }

    pub fn set_labels(&mut self, tab_title: &str, zoom: FontZoom, keyboard_on: bool) {
        self.buttons[0].label = format!("Tabs {tab_title}");
        self.buttons[2].label = format!("Zoom {}", zoom.label());
        self.buttons[7].label = if keyboard_on { "Verberg" } else { "Toetsen" }.into();
    }

    pub fn draw(&self, canvas: &mut Canvas, font: &Font) {
        for button in &self.buttons {
            button.draw(canvas, font);
        }
    }

    pub fn touch(&mut self, ev: Gesture) -> Option<ToolbarAction> {
        clicked(&mut self.buttons, ev).map(|i| TOOLBAR[i].0)
    }

    pub fn cancel_input(&mut self) {
        for button in &mut self.buttons {
            button.pressed = false;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::input::Gesture::{Down, Move, Up};

    fn font() -> Font {
        Font::parse(&crate::font::tests::tiny()).unwrap()
    }

    #[test]
    fn font_zoom_skips_unavailable_files_and_uses_loaded_faces() {
        use std::fs;
        use std::io::Write;
        let dir = std::env::temp_dir().join(format!("i14-terminal-fonts-{}", std::process::id()));
        fs::create_dir(&dir).unwrap();
        let mut fonts = TermFonts::load(font(), &dir);
        assert_eq!(fonts.cycle(), FontZoom::Normal);
        assert!(std::ptr::eq(fonts.current(), &fonts.normal));
        for filename in ["ter-116n.psf.gz", "ter-124n.psf.gz"] {
            let mut file = flate2::write::GzEncoder::new(
                fs::File::create(dir.join(filename)).unwrap(),
                flate2::Compression::fast(),
            );
            file.write_all(&crate::font::tests::tiny()).unwrap();
            file.finish().unwrap();
        }
        let mut fonts = TermFonts::load(font(), &dir);
        assert_eq!(fonts.label(), "M");
        assert_eq!(fonts.cycle(), FontZoom::Large);
        assert_eq!(fonts.label(), "L");
        assert!(std::ptr::eq(fonts.current(), fonts.large.as_ref().unwrap()));
        assert_eq!(fonts.cycle(), FontZoom::Compact);
        assert_eq!(fonts.label(), "S");
        assert!(std::ptr::eq(
            fonts.current(),
            fonts.compact.as_ref().unwrap()
        ));
        fonts.cycle();
        assert_eq!(fonts.zoom(), FontZoom::Normal);
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn tabs_keep_shell_and_view_on_switch_and_resize() {
        let mut tabs = TabManager::default();
        assert_eq!(tabs.active_index(), None);
        tabs.close_active();
        assert!(!tabs.switch(0));
        for i in 0..MAX_TABS {
            assert!(tabs.new_tab(10, 2));
            assert_eq!(tabs.active_index(), Some(i));
            let t = tabs.active_mut().unwrap();
            assert_eq!(t.title, format!("#{}", i + 1));
            t.session.vt.feed_str("first\r\nsecond\r\nthird");
            t.back = i;
        }
        assert!(!tabs.new_tab(2, 2));
        assert!(!tabs.switch(MAX_TABS));
        assert_eq!(tabs.count(), MAX_TABS);
        assert!(tabs.switch(2));
        assert_eq!(tabs.active().unwrap().back, 2);
        tabs.resize_all(12, 2);
        for i in 0..MAX_TABS {
            tabs.switch(i);
            let t = tabs.active().unwrap();
            assert_eq!((t.session.vt.cols, t.session.vt.rows), (12, 2));
            assert_eq!(t.back, i.min(t.session.vt.scrollback.len()));
        }
        tabs.close_active();
        assert_eq!(tabs.active().unwrap().title, "#3");
        tabs.switch(1);
        tabs.close_active();
        assert_eq!(tabs.active().unwrap().title, "#3");
        tabs.new_tab(0, 0);
        assert_eq!(tabs.active().unwrap().title, "#5");
        assert!(!tabs.read_fd(-1).unwrap());
        tabs.close_all();
        assert!(tabs.all_fds().is_empty());
        assert_eq!(tabs.count(), 0);
        assert!(tabs.active_mut().is_none());
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn reads_from_a_background_shell_until_it_exits() {
        use std::time::{Duration, Instant};
        let mut tabs = TabManager::default();
        tabs.new_tab(40, 8);
        let t = tabs.active_mut().unwrap();
        assert!(t.alive());
        let fd = t.session.fd().unwrap();
        t.session.write(b"echo $((317+29)); exit\r");
        tabs.new_tab(40, 8);
        assert_eq!(tabs.all_fds().len(), 2);
        let until = Instant::now() + Duration::from_secs(10);
        while tabs.read_fd(fd).unwrap() {
            assert!(Instant::now() < until, "background shell did not exit");
            std::thread::sleep(Duration::from_millis(10));
        }
        assert_eq!(tabs.active_index(), Some(1));
        assert!(!tabs.active().unwrap().session.vt.text().contains("346"));
        assert_eq!(tabs.all_fds().len(), 1);
        tabs.switch(0);
        let t = tabs.active().unwrap();
        assert!(!t.alive());
        assert!(t.session.vt.text().contains("346"));
    }

    #[test]
    fn clipboard_follows_vt_view_and_excludes_hidden_main_screen() {
        let mut vt = Vt::new(24, 2, 10);
        let mut clip = Clipboard::default();
        assert_eq!(clip.copy_last_line(&vt), None);
        vt.feed_str("  één  \r\ntwee\r\n  ");
        assert_eq!(clip.copy_last_line(&vt).as_deref(), Some("twee"));
        assert_eq!(clip.copy_line(&vt, 1, 0).as_deref(), Some("één"));
        assert_eq!(clip.copy_line(&vt, 1, 2), None);
        assert_eq!(clip.paste_bytes(), "één".as_bytes());
        vt.feed_str("\r\n\r\n");
        assert_eq!(clip.copy_last_line(&vt).as_deref(), Some("twee"));
        vt.feed_str("\x1b[?1049h");
        assert_eq!(clip.copy_last_line(&vt), None);
        vt.feed_str("\x1b[Halt");
        assert_eq!(clip.copy_line(&vt, usize::MAX, 0).as_deref(), Some("alt"));
        assert_eq!(clip.copy_last_line(&vt).as_deref(), Some("alt"));
    }

    #[test]
    fn paste_normalizes_line_endings_and_bounds_utf8_without_control_keys() {
        let mut clip = Clipboard {
            text: "é\r\nβ\n\0\x03\x1b\rλ".into(),
        };
        assert_eq!(clip.paste_bytes(), "é\rβ\r\rλ".as_bytes());
        clip.text = format!("{}é", "x".repeat(MAX_PASTE_BYTES - 1));
        assert_eq!(clip.paste_bytes(), vec![b'x'; MAX_PASTE_BYTES - 1]);
        clip.text = "é".repeat(MAX_PASTE_BYTES);
        assert_eq!(
            clip.paste_bytes(),
            "é".repeat(MAX_PASTE_BYTES / 2).as_bytes()
        );
    }

    #[test]
    fn volume_history_only_on_press() {
        for (code, name) in [(KEY_VOLUMEUP, "up"), (KEY_VOLUMEDOWN, "down")] {
            assert_eq!(
                map_volume_key(code, true).unwrap().key(),
                Key::plain(KeyName::Named(name))
            );
            assert_eq!(map_volume_key(code, false), None);
        }
        assert_eq!(map_volume_key(crate::input::KEY_POWER, true), None);
    }

    #[test]
    fn snippet_taps_follow_drawn_cells() {
        let mut bar = SnippetBar::new(rect(2, 4, 721, 81));
        let mut canvas = Canvas::new(724, 85, None);
        for (i, snippet) in SNIPPETS.iter().enumerate() {
            let x = 2 + (i % 4) as i32 * 180;
            let y = 4 + (i / 4) as i32 * 40;
            assert_eq!(bar.touch(Down(x, y)), None);
            bar.draw(&mut canvas, &font());
            assert_eq!(canvas.pixel(x, y), crate::widgets::PANEL_HI);
            assert_eq!(bar.touch(Up(x, y)), Some(snippet.bytes));
        }
        bar.touch(Down(2, 4));
        bar.touch(Move(722, 84));
        assert_eq!(bar.touch(Up(2, 4)), None);
        bar.touch(Down(722, 84));
        bar.cancel_input();
        assert_eq!(bar.touch(Up(722, 84)), None);
    }

    #[test]
    fn toolbar_updates_labels_and_dispatches_each_button_once() {
        let mut bar = TermToolbar::new(rect(0, 0, 720, 50));
        bar.set_labels("#3", FontZoom::Compact, false);
        assert_eq!(bar.buttons[0].label, "Tabs #3");
        assert_eq!(bar.buttons[2].label, "Zoom S");
        assert_eq!(bar.buttons[7].label, "Toetsen");
        bar.set_labels("#1", FontZoom::Normal, true);
        assert_eq!(bar.buttons[7].label, "Verberg");
        let mut canvas = Canvas::new(720, 50, None);
        for (i, (action, _)) in TOOLBAR.iter().enumerate() {
            let x = i as i32 * 90;
            assert_eq!(bar.touch(Down(x, 0)), None);
            bar.draw(&mut canvas, &font());
            assert_eq!(canvas.pixel(x, 0), crate::widgets::PANEL_HI);
            assert_eq!(bar.touch(Up(x, 0)), Some(*action));
            assert_eq!(bar.touch(Up(x, 0)), None);
        }
        bar.touch(Down(0, 0));
        bar.cancel_input();
        assert_eq!(bar.touch(Up(0, 0)), None);
    }
}
