//! Buttons, a scrolling list, a text field and the on-screen keyboard, as
//! `i14ui/widgets.py`. Instead of calling callbacks, widgets return what
//! happened (clicked, row tapped, key pressed) and the page acts on it.

use std::collections::BTreeSet;
use std::time::{Duration, Instant};

use crate::canvas::{Canvas, Rgb};
use crate::font::Font;
use crate::input::{Gesture, Key, KeyName};

pub const BG: Rgb = [12, 14, 18];
pub const FG: Rgb = [235, 235, 235];
pub const DIM: Rgb = [140, 145, 155];
pub const ACCENT: Rgb = [90, 160, 255];
pub const PANEL: Rgb = [32, 36, 44];
pub const PANEL_HI: Rgb = [60, 70, 90];
pub const KEY: Rgb = [52, 56, 66];
pub const KEY_HI: Rgb = [100, 110, 130];
pub const KEY_MOD: Rgb = [38, 42, 50];
pub const GREEN: Rgb = [80, 220, 100];
pub const RED: Rgb = [240, 80, 70];
pub const YELLOW: Rgb = [240, 200, 80];
/// Pixels a finger may move and still tap.
pub const TAP_SLOP: i32 = 24;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Rect {
    pub x: i32,
    pub y: i32,
    pub w: i32,
    pub h: i32,
}

pub const fn rect(x: i32, y: i32, w: i32, h: i32) -> Rect {
    Rect { x, y, w, h }
}

impl Rect {
    pub fn contains(&self, x: i32, y: i32) -> bool {
        self.x <= x && x < self.x + self.w && self.y <= y && y < self.y + self.h
    }
}

/// Python's floor division (`//`) for possibly negative numerators.
pub fn floor_div(a: i32, b: i32) -> i32 {
    a.div_euclid(b)
}

pub fn center_text(
    c: &mut Canvas,
    r: Rect,
    text: &str,
    font: &Font,
    color: Rgb,
    bg: Rgb,
    scale: usize,
) {
    let mut text = text;
    let mut tw = c.text_width(text, font, scale);
    if tw > r.w - 8 {
        let n = floor_div(r.w - 8, (font.w * scale) as i32).max(1) as usize;
        text = text.char_indices().nth(n).map_or(text, |(i, _)| &text[..i]);
        tw = (n * font.w * scale) as i32;
    }
    let x = r.x + floor_div(r.w - tw, 2);
    let y = r.y + floor_div(r.h - (font.h * scale) as i32, 2);
    c.text(x, y, text, font, color, bg, scale, None);
}

pub struct Button {
    pub rect: Rect,
    pub label: String,
    pub color: Rgb,
    pub fg: Rgb,
    pub scale: usize,
    pub pressed: bool,
}

impl Button {
    pub fn new(rect: Rect, label: impl Into<String>) -> Self {
        Self {
            rect,
            label: label.into(),
            color: PANEL,
            fg: FG,
            scale: 1,
            pressed: false,
        }
    }

    pub fn color(mut self, c: Rgb) -> Self {
        self.color = c;
        self
    }

    pub fn fg(mut self, c: Rgb) -> Self {
        self.fg = c;
        self
    }

    pub fn scale(mut self, s: usize) -> Self {
        self.scale = s;
        self
    }

    pub fn draw(&self, c: &mut Canvas, font: &Font) {
        let bg = if self.pressed { PANEL_HI } else { self.color };
        let r = self.rect;
        c.fill(r.x, r.y, r.w, r.h, bg);
        center_text(c, r, &self.label, font, self.fg, bg, self.scale);
    }

    /// (handled, clicked): handled is Python's return value; clicked means the action runs.
    pub fn touch(&mut self, ev: Gesture) -> (bool, bool) {
        match ev {
            Gesture::Down(x, y) => {
                self.pressed = self.rect.contains(x, y);
                (self.pressed, false)
            }
            Gesture::Move(x, y) => {
                if self.pressed && !self.rect.contains(x, y) {
                    self.pressed = false;
                }
                (self.pressed, false)
            }
            Gesture::Up(x, y) => {
                let was = std::mem::replace(&mut self.pressed, false);
                if was && self.rect.contains(x, y) {
                    (true, true)
                } else {
                    (false, false)
                }
            }
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Item {
    pub text: String,
    pub sub: String,
    pub color: Rgb,
}

/// Rows of (text, subtext, color); drag scrolls, a tap reports the row index.
pub struct ListView {
    pub rect: Rect,
    pub row_h: i32,
    pub items: Vec<Item>,
    pub offset: i32,
    /// (y, offset, rows unchanged since the finger went down).
    pub start: Option<(i32, i32, bool)>,
    pub pressed: Option<usize>,
}

impl ListView {
    pub fn new(rect: Rect) -> Self {
        Self {
            rect,
            row_h: 100,
            items: Vec::new(),
            offset: 0,
            start: None,
            pressed: None,
        }
    }

    pub fn set_items(&mut self, items: Vec<Item>) {
        if items != self.items {
            // New scan results under a finger: never tap a row that moved or went.
            self.pressed = None;
            if let Some(s) = &mut self.start {
                s.2 = false;
            }
        }
        self.items = items;
        self.offset = self.offset.min(self.max()).max(0);
    }

    fn max(&self) -> i32 {
        (self.items.len() as i32 * self.row_h - self.rect.h).max(0)
    }

    pub fn draw(&self, c: &mut Canvas, font: &Font, small: &Font) {
        let Rect { x, y, w, h } = self.rect;
        c.fill(x, y, w, h, BG);
        let first = floor_div(self.offset, self.row_h).max(0) as usize;
        let end = self
            .items
            .len()
            .min(first + (floor_div(h, self.row_h) + 2).max(0) as usize);
        for i in first..end {
            let top = y + i as i32 * self.row_h - self.offset;
            if top >= y + h {
                break;
            }
            let it = &self.items[i];
            let bg = if self.pressed == Some(i) {
                PANEL_HI
            } else {
                PANEL
            };
            let (vis_top, vis_bot) = (top.max(y), (top + self.row_h - 6).min(y + h));
            if vis_bot <= vis_top {
                continue;
            }
            c.fill(x, vis_top, w, vis_bot - vis_top, bg);
            if top >= y && top + self.row_h <= y + h {
                c.text(
                    x + 20,
                    top + 14,
                    &it.text,
                    font,
                    it.color,
                    bg,
                    1,
                    Some(w - 40),
                );
                if !it.sub.is_empty() {
                    c.text(
                        x + 20,
                        top + 20 + font.h as i32,
                        &it.sub,
                        small,
                        DIM,
                        bg,
                        1,
                        Some(w - 40),
                    );
                }
            }
        }
        if self.items.is_empty() {
            c.text(x + 20, y + 20, "(leeg)", small, DIM, BG, 1, None);
        }
    }

    /// (handled, tapped row).
    pub fn touch(&mut self, ev: Gesture) -> (bool, Option<usize>) {
        let Rect { y, .. } = self.rect;
        match ev {
            Gesture::Down(px, py) => {
                if !self.rect.contains(px, py) {
                    self.start = None;
                    return (false, None);
                }
                self.start = Some((py, self.offset, true));
                let i = floor_div(py - y + self.offset, self.row_h);
                self.pressed = (i >= 0 && (i as usize) < self.items.len()).then_some(i as usize);
                (true, None)
            }
            Gesture::Move(_, py) => {
                let Some((y0, off0, _)) = self.start else {
                    return (false, None);
                };
                if (py - y0).abs() > TAP_SLOP {
                    self.pressed = None;
                    self.offset = (off0 - (py - y0)).min(self.max()).max(0);
                }
                (true, None)
            }
            Gesture::Up(_, py) => {
                let Some((y0, _, same)) = self.start.take() else {
                    return (false, None);
                };
                let i = self.pressed.take();
                let tapped =
                    i.filter(|&i| same && i < self.items.len() && (py - y0).abs() <= TAP_SLOP);
                (true, tapped)
            }
        }
    }
}

pub struct TextField {
    pub rect: Rect,
    pub label: String,
    pub secret: bool,
    pub maxlen: usize,
    pub value: String,
    pub show: bool,
    // None follows the end, including when a caller supplies an initial value.
    cursor: Option<usize>,
}

/// Python's `str.isprintable()` for one character, close enough for keyboard input.
fn printable(ch: char) -> bool {
    ch == ' ' || !(ch.is_control() || ch.is_whitespace() || ('\u{e000}'..='\u{f8ff}').contains(&ch))
}

impl TextField {
    pub fn new(rect: Rect, label: impl Into<String>, secret: bool, maxlen: usize) -> Self {
        Self {
            rect,
            label: label.into(),
            secret,
            maxlen,
            value: String::new(),
            show: false,
            cursor: None,
        }
    }

    /// Insertion point in Unicode scalar values.
    pub fn cursor(&self) -> usize {
        self.cursor
            .unwrap_or(usize::MAX)
            .min(self.value.chars().count())
    }

    pub fn key(&mut self, k: Key) -> bool {
        let len = self.value.chars().count();
        let cur = self.cursor();
        let byte = |pos| {
            self.value
                .char_indices()
                .nth(pos)
                .map_or(self.value.len(), |(i, _)| i)
        };
        let next = match k.name {
            KeyName::Named("left") => cur.saturating_sub(1),
            KeyName::Named("right") => (cur + 1).min(len),
            KeyName::Named("home") => 0,
            KeyName::Named("end") => len,
            KeyName::Named("backspace") => {
                let prev = cur.saturating_sub(1);
                self.value.replace_range(byte(prev)..byte(cur), "");
                prev
            }
            KeyName::Named("delete") => {
                self.value.replace_range(byte(cur)..byte(cur + 1), "");
                cur
            }
            KeyName::Char(ch) if !k.ctrl && printable(ch) && len < self.maxlen => {
                self.value.insert(byte(cur), ch);
                cur + 1
            }
            _ => return false,
        };
        self.cursor = (next < self.value.chars().count()).then_some(next);
        true
    }

    fn window(&self, font: &Font) -> (usize, usize) {
        let n = (self.rect.w.saturating_sub(40).max(0) as usize) / font.w.max(1);
        let end_start = self.value.chars().count().saturating_sub(n);
        (self.cursor().saturating_sub(n / 2).min(end_start), n)
    }

    pub fn tap(&mut self, x: i32, y: i32, font: &Font) -> bool {
        if !self.rect.contains(x, y) {
            return false;
        }
        let (start, n) = self.window(font);
        let dx = x.saturating_sub(self.rect.x).saturating_sub(16).max(0) as usize;
        let col = (dx + font.w / 2) / font.w.max(1);
        let pos = start + col.min(n);
        self.cursor = (pos < self.value.chars().count()).then_some(pos);
        true
    }

    pub fn draw(&self, c: &mut Canvas, font: &Font, small: &Font) -> i32 {
        let Rect { x, y, w, h } = self.rect;
        c.text(x, y, &self.label, small, DIM, BG, 1, None);
        let fy = y + small.h as i32 + 8;
        let fh = h - small.h as i32 - 8;
        c.fill(x, fy, w, fh, PANEL);
        let (start, n) = self.window(font);
        let mut shown: String = self
            .value
            .chars()
            .skip(start)
            .take(n)
            .map(|ch| if self.secret && !self.show { '*' } else { ch })
            .collect();
        let cy = fy + floor_div(fh - font.h as i32, 2);
        let cursor = self.cursor();
        if cursor == self.value.chars().count() {
            shown.push('_');
        }
        let width = c.text(x + 16, cy, &shown, font, FG, PANEL, 1, None);
        if cursor < self.value.chars().count() {
            c.fill(
                x + 16 + ((cursor - start) * font.w) as i32,
                cy,
                2,
                font.h as i32,
                FG,
            );
        }
        width
    }
}

/// On-screen keyboard key: label, output (a character or a name), width in units.
type KeyDef = (Option<&'static str>, Option<&'static str>, f64);

fn chars(s: &'static str) -> Vec<KeyDef> {
    // Each ASCII character of s is a key of width 1 whose label and output are that character.
    (0..s.len())
        .map(|i| (Some(&s[i..i + 1]), Some(&s[i..i + 1]), 1.0))
        .collect()
}

fn layout(name: Layout) -> Vec<Vec<KeyDef>> {
    let k = |l: &'static str, o: &'static str, w: f64| (Some(l), Some(o), w);
    let cat = |a: Vec<KeyDef>, b: Vec<KeyDef>| a.into_iter().chain(b).collect::<Vec<_>>();
    match name {
        Layout::Letters => vec![
            chars("qwertyuiop"),
            cat(vec![(None, None, 0.5)], chars("asdfghjkl")),
            cat(
                cat(vec![k("shift", "shift", 1.5)], chars("zxcvbnm")),
                vec![k("<x", "backspace", 1.5)],
            ),
            vec![
                k("123", "sym", 1.5),
                k(",", ",", 1.0),
                k("", " ", 5.0),
                k(".", ".", 1.0),
                k("enter", "enter", 1.5),
            ],
        ],
        Layout::Sym => vec![
            chars("1234567890"),
            chars("-/:;()$&@\""),
            cat(
                cat(vec![k("#+=", "more", 1.5)], chars(".,?!'*+")),
                vec![k("<x", "backspace", 1.5)],
            ),
            vec![
                k("abc", "abc", 1.5),
                k("_", "_", 1.0),
                k("", " ", 5.0),
                k("=", "=", 1.0),
                k("enter", "enter", 1.5),
            ],
        ],
        Layout::More => vec![
            chars("[]{}#%^*+="),
            chars("_\\|~<>`@$&"),
            cat(
                cat(vec![k("123", "sym", 1.5)], chars(".,?!'\";")),
                vec![k("<x", "backspace", 1.5)],
            ),
            vec![
                k("abc", "abc", 1.5),
                k(":", ":", 1.0),
                k("", " ", 5.0),
                k("/", "/", 1.0),
                k("enter", "enter", 1.5),
            ],
        ],
    }
}

fn terminal_rows() -> [Vec<KeyDef>; 2] {
    let row = |keys: &[(&'static str, &'static str)]| {
        keys.iter()
            .map(|&(label, out)| (Some(label), Some(out), 1.0))
            .collect()
    };
    [
        row(&[
            ("ESC", "esc"),
            ("TAB", "tab"),
            ("CTRL", "ctrl"),
            ("ALT", "alt"),
            ("←", "left"),
            ("↓", "down"),
            ("↑", "up"),
            ("→", "right"),
            ("|", "|"),
            ("-", "-"),
        ]),
        row(&[
            ("HOME", "home"),
            ("END", "end"),
            ("PGUP", "pgup"),
            ("PGDN", "pgdn"),
            ("DEL", "delete"),
            ("^C", "^C"),
            ("^D", "^D"),
            ("^L", "^L"),
            ("/", "/"),
            ("~", "~"),
        ]),
    ]
}

fn alternate(out: &str) -> Option<&'static str> {
    let ch = single_char(out)?;
    let i = "qwertyuiopasdfghjklzxcvbnm,.".find(ch)?;
    "1234567890@#$_&-+()*\"':;!?<>".get(i..i + 1)
}

fn arrow_fallback(label: &str) -> Option<&'static str> {
    Some(match label {
        "←" => "<",
        "↑" => "^",
        "→" => ">",
        "↓" => "v",
        _ => return None,
    })
}

const REPEAT: [&str; 6] = ["backspace", "left", "right", "up", "down", "delete"];
const LONG_PRESS: Duration = Duration::from_millis(350);
const TRACKPAD_STEP: i32 = 32;
const MODIFIERS: [&str; 6] = ["shift", "sym", "abc", "more", "ctrl", "alt"];
const REPEAT_DELAY: Duration = Duration::from_millis(450);
const REPEAT_EVERY: Duration = Duration::from_millis(80);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Layout {
    Letters,
    Sym,
    More,
}

/// A laid-out key: drawn rect (with a gap), label, output, touch rect (gap included).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct KeyRect {
    pub rect: Rect,
    pub label: &'static str,
    pub out: &'static str,
    pub hit: Rect,
}

fn single_char(s: &str) -> Option<char> {
    let mut it = s.chars();
    it.next().filter(|_| it.next().is_none())
}

pub struct Keyboard {
    pub width: i32,
    pub bottom: i32,
    pub terminal_row: bool,
    pub layout: Layout,
    /// 0 off, 1 next letter, 2 caps lock.
    pub shift: u8,
    pub ctrl: bool,
    pub ctrl_lock: bool,
    pub alt: bool,
    // One pending key. A rollover commits its predecessor in press order.
    owner: Option<i32>,
    retired: BTreeSet<i32>,
    alternate: Option<&'static str>,
    track_x: i32,
    dragged: bool,
    pub active: Option<KeyRect>,
    pub repeat_at: Option<Instant>,
    pub repeated: bool,
    pub keys: Vec<KeyRect>,
}

impl Keyboard {
    pub const ROW_H: i32 = 92;

    pub fn new(width: i32, bottom: i32, terminal_row: bool) -> Self {
        let mut k = Self {
            width,
            bottom,
            terminal_row,
            layout: Layout::Letters,
            shift: 0,
            ctrl: false,
            ctrl_lock: false,
            alt: false,
            owner: None,
            retired: BTreeSet::new(),
            alternate: None,
            track_x: 0,
            dragged: false,
            active: None,
            repeat_at: None,
            repeated: false,
            keys: Vec::new(),
        };
        k.build();
        k
    }

    fn row_heights(&self) -> (i32, i32) {
        if self.bottom <= 800 {
            // Leave 360 px for terminal text below the status bar and toolbar.
            (40, 28)
        } else {
            (Self::ROW_H, Self::ROW_H / 2)
        }
    }

    pub fn height(&self) -> i32 {
        let (typing, shortcut) = self.row_heights();
        4 * typing + if self.terminal_row { 2 * shortcut } else { 0 }
    }

    pub fn top(&self) -> i32 {
        self.bottom - self.height()
    }

    fn build(&mut self) {
        let (row_height, shortcut_height) = self.row_heights();
        let extras = self
            .terminal_row
            .then(terminal_rows)
            .into_iter()
            .flatten()
            .map(|row| (row, shortcut_height));
        let rows = extras.chain(layout(self.layout).into_iter().map(|row| (row, row_height)));
        self.keys.clear();
        let mut y = self.top();
        for (row, height) in rows {
            let units: f64 = row.iter().fold(0.0, |s, k| s + k.2);
            let unit = self.width as f64 / units;
            let mut x = 0.0f64;
            for (label, out, wu) in row {
                let w = wu * unit;
                if let (Some(label), Some(out)) = (label, out) {
                    // Drawn with a small gap; the gap still belongs to the key.
                    let (x0, x1) = (x as i32, (x + w) as i32);
                    self.keys.push(KeyRect {
                        rect: rect(x0 + 3, y + 4, x1 - x0 - 6, height - 8),
                        label,
                        out,
                        hit: rect(x0, y, x1 - x0, height),
                    });
                }
                x += w;
            }
            y += height;
        }
    }

    pub fn set_terminal_row(&mut self, on: bool) {
        self.cancel();
        if !on {
            self.ctrl = false;
            self.ctrl_lock = false;
            self.alt = false;
        }
        self.terminal_row = on;
        self.build();
    }

    pub fn resize(&mut self, width: i32, bottom: i32) {
        self.cancel();
        self.width = width.max(0);
        self.bottom = bottom.max(0);
        self.build();
    }

    pub fn cancel(&mut self) {
        self.owner = None;
        self.retired.clear();
        self.active = None;
        self.repeat_at = None;
        self.repeated = false;
        self.alternate = None;
        self.dragged = false;
    }

    pub fn key_at(&self, x: i32, y: i32) -> Option<KeyRect> {
        self.keys.iter().find(|k| k.hit.contains(x, y)).copied()
    }

    pub fn draw(&self, c: &mut Canvas, font: &Font) {
        c.fill(0, self.top(), self.width, self.height(), BG);
        for k in &self.keys {
            let lit = self
                .active
                .is_some_and(|a| a.out == k.out && a.rect == k.rect)
                || (k.out == "shift" && self.shift != 0)
                || (k.out == "ctrl" && self.ctrl)
                || (k.out == "alt" && self.alt);
            let one = single_char(k.out);
            let modifier = MODIFIERS.contains(&k.out) || k.out == "backspace" || k.out == "enter";
            let bg = if lit {
                KEY_HI
            } else if modifier || (one.is_none() && k.out != " ") {
                KEY_MOD
            } else {
                KEY
            };
            let mut text = k.label.to_string();
            if let Some(fb) = arrow_fallback(k.label) {
                if !font.has(single_char(k.label).unwrap()) {
                    text = fb.to_string();
                }
            }
            if k.out == "shift" && self.shift == 2 {
                text = "CAPS".into();
            } else if k.out == "ctrl" && self.ctrl_lock {
                text = "LOCK".into();
            } else if one.is_some_and(char::is_alphabetic) && self.shift != 0 {
                text = k.label.to_uppercase();
            }
            c.fill(k.rect.x, k.rect.y, k.rect.w, k.rect.h, bg);
            center_text(c, k.rect, &text, font, FG, bg, 1);
        }
        // Non-terminal keyboards are also used for passwords.
        if let Some(k) = self
            .active
            .filter(|k| self.terminal_row && k.out != " " && single_char(k.out).is_some())
        {
            let label = self.alternate.unwrap_or(k.out);
            let text = if self.shift != 0 {
                label.to_ascii_uppercase()
            } else {
                label.to_string()
            };
            let w = k.rect.w.max(font.w as i32 + 10).min(c.w);
            let h = (font.h as i32 + 14).min(c.h);
            let x = (k.rect.x + (k.rect.w - w) / 2).clamp(0, c.w - w);
            let y = (k.rect.y - h).clamp(0, c.h - h);
            c.fill(x, y, w, h, ACCENT);
            center_text(c, rect(x, y, w, h), &text, font, BG, ACCENT, 1);
        }
    }

    fn arm(&mut self, k: Option<KeyRect>, x: i32, now: Instant) {
        self.active = k;
        self.repeated = false;
        self.dragged = false;
        self.track_x = x;
        self.alternate = None;
        self.repeat_at = k.and_then(|key| {
            if REPEAT.contains(&key.out) {
                now.checked_add(REPEAT_DELAY)
            } else if self.layout == Layout::Letters && alternate(key.out).is_some() {
                now.checked_add(LONG_PRESS)
            } else {
                None
            }
        });
    }

    fn finish(&mut self, now: Instant) -> Option<Key> {
        let key = self.active?;
        if self.repeated || self.dragged {
            return None;
        }
        let out = if self.repeat_at.is_some_and(|at| at <= now) && self.layout == Layout::Letters {
            alternate(key.out).unwrap_or(key.out)
        } else {
            key.out
        };
        self.press(out)
    }

    /// Legacy single-contact API: at most one trackpad step per motion event.
    pub fn touch(&mut self, ev: Gesture, now: Instant) -> (bool, Option<Key>) {
        let (handled, keys) = self.contact(0, ev, now, 1);
        (handled, keys.into_iter().next())
    }

    pub fn touch_slot(&mut self, slot: i32, ev: Gesture, now: Instant) -> (bool, Vec<Key>) {
        self.contact(slot, ev, now, i32::MAX)
    }

    fn contact(
        &mut self,
        slot: i32,
        ev: Gesture,
        now: Instant,
        max_steps: i32,
    ) -> (bool, Vec<Key>) {
        let mut keys = Vec::new();
        let (x, y, released) = match ev {
            Gesture::Down(x, y) => {
                self.retired.remove(&slot);
                let mut key = self.key_at(x, y);
                if key.is_none() {
                    return (y >= self.top() && y < self.bottom, keys);
                }
                if let Some(prev) = self.owner.filter(|&prev| prev != slot) {
                    self.retired.insert(prev);
                    keys.extend(self.finish(now));
                    // The previous thumb may have switched layouts.
                    key = self.key_at(x, y);
                }
                self.owner = Some(slot);
                self.arm(key, x, now);
                return (true, keys);
            }
            Gesture::Move(x, y) => (x, y, false),
            Gesture::Up(x, y) => (x, y, true),
        };
        if self.retired.contains(&slot) {
            if released {
                self.retired.remove(&slot);
            }
            return (true, keys);
        }
        if self.owner != Some(slot) {
            return (y >= self.top() && y < self.bottom, keys);
        }
        if self.active.is_some_and(|key| key.out == " ") {
            // Ignore off-screen deltas and keep the fractional step when reversing.
            let x = x.clamp(0, self.width.max(0));
            let steps = ((x - self.track_x) / TRACKPAD_STEP).clamp(-max_steps, max_steps);
            if steps != 0 {
                self.dragged = true;
                let out = if steps < 0 { "left" } else { "right" };
                self.track_x += steps * TRACKPAD_STEP;
                for _ in 0..steps.unsigned_abs() {
                    keys.extend(self.press(out));
                }
            }
        } else if !released && self.active.is_some() && self.alternate.is_none() {
            let key = self.key_at(x, y);
            if key != self.active {
                self.arm(key, x, now);
            }
        }
        if released {
            keys.extend(self.finish(now));
            self.owner = None;
            self.arm(None, x, now);
        }
        (true, keys)
    }

    /// Commit a long-press alternate once, or repeat a held editing key.
    pub fn tick(&mut self, now: Instant) -> Option<Key> {
        let k = self.active?;
        if now < self.repeat_at? {
            return None;
        }
        self.repeated = true;
        if REPEAT.contains(&k.out) {
            self.repeat_at = now.checked_add(REPEAT_EVERY);
            return self.press(k.out);
        }
        self.repeat_at = None;
        self.alternate = alternate(k.out);
        self.press(self.alternate?)
    }

    fn press(&mut self, out: &'static str) -> Option<Key> {
        match out {
            "shift" => self.shift = (self.shift + 1) % 3,
            "sym" | "more" | "abc" => {
                self.layout = match out {
                    "sym" => Layout::Sym,
                    "more" => Layout::More,
                    _ => Layout::Letters,
                };
                self.build();
            }
            "ctrl" => {
                (self.ctrl, self.ctrl_lock) = match (self.ctrl, self.ctrl_lock) {
                    (false, _) => (true, false),
                    (true, false) => (true, true),
                    (true, true) => (false, false),
                };
            }
            "alt" => self.alt = !self.alt,
            "^C" | "^D" | "^L" => {
                self.ctrl = self.ctrl_lock;
                self.alt = false;
                let ch = match out {
                    "^C" => 'c',
                    "^D" => 'd',
                    _ => 'l',
                };
                return Some(Key {
                    name: KeyName::Char(ch),
                    ctrl: true,
                    alt: false,
                });
            }
            _ => {
                let name = match single_char(out) {
                    Some(ch) if ch.is_alphabetic() && self.shift != 0 => {
                        if self.shift == 1 {
                            self.shift = 0;
                        }
                        KeyName::Char(ch.to_ascii_uppercase())
                    }
                    Some(ch) => KeyName::Char(ch),
                    None => KeyName::Named(out),
                };
                let ctrl = std::mem::replace(&mut self.ctrl, self.ctrl_lock);
                return Some(Key {
                    name,
                    ctrl,
                    alt: std::mem::take(&mut self.alt),
                });
            }
        }
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn button_clicks_only_when_released_inside() {
        let mut b = Button::new(rect(10, 10, 50, 50), "x");
        assert_eq!(b.touch(Gesture::Down(20, 20)), (true, false));
        assert_eq!(b.touch(Gesture::Up(21, 21)), (true, true));
        b.touch(Gesture::Down(20, 20));
        assert_eq!(b.touch(Gesture::Move(100, 100)), (false, false));
        assert_eq!(b.touch(Gesture::Up(20, 20)), (false, false));
    }

    #[test]
    fn list_tap_and_drag() {
        let mut l = ListView::new(rect(0, 100, 300, 250));
        l.set_items(
            (0..5)
                .map(|i| Item {
                    text: format!("r{i}"),
                    sub: String::new(),
                    color: FG,
                })
                .collect(),
        );
        l.touch(Gesture::Down(50, 150));
        assert_eq!(l.touch(Gesture::Up(50, 150)), (true, Some(0)));
        l.touch(Gesture::Down(50, 300));
        l.touch(Gesture::Move(50, 200));
        assert_eq!(l.offset, 100);
        assert_eq!(l.touch(Gesture::Up(50, 200)), (true, None));
        // rows change under the finger: no tap
        l.touch(Gesture::Down(50, 150));
        l.set_items(vec![]);
        assert_eq!(l.touch(Gesture::Up(50, 150)), (true, None));
    }

    #[test]
    fn keyboard_shift_and_ctrl() {
        let now = Instant::now();
        let mut k = Keyboard::new(720, 1600, true);
        let at = |k: &Keyboard, out: &str| k.keys.iter().find(|r| r.out == out).unwrap().hit;
        let tap = |k: &mut Keyboard, out: &str| {
            let r = at(k, out);
            k.touch(Gesture::Down(r.x + 5, r.y + 5), now);
            k.touch(Gesture::Up(r.x + 5, r.y + 5), now).1
        };
        assert_eq!(tap(&mut k, "shift"), None);
        assert_eq!(tap(&mut k, "a"), Some(Key::plain(KeyName::Char('A'))));
        assert_eq!(tap(&mut k, "a"), Some(Key::plain(KeyName::Char('a'))));
        tap(&mut k, "ctrl");
        assert_eq!(
            tap(&mut k, "c"),
            Some(Key {
                name: KeyName::Char('c'),
                ctrl: true,
                alt: false
            })
        );
        assert_eq!(tap(&mut k, "up"), Some(Key::plain(KeyName::Named("up"))));
        tap(&mut k, "sym");
        assert_eq!(k.layout, Layout::Sym);
    }

    fn point(k: &Keyboard, out: &str) -> (i32, i32) {
        let r = k.keys.iter().find(|k| k.out == out).unwrap().hit;
        (r.x + r.w / 2, r.y + r.h / 2)
    }

    fn tap(k: &mut Keyboard, out: &str, now: Instant) -> Option<Key> {
        let (x, y) = point(k, out);
        k.touch(Gesture::Down(x, y), now);
        k.touch(Gesture::Up(x, y), now).1
    }

    fn letter(ch: char) -> Key {
        Key::plain(KeyName::Char(ch))
    }
    fn named(name: &'static str) -> Key {
        Key::plain(KeyName::Named(name))
    }

    #[test]
    fn terminal_shortcuts_and_modifiers() {
        let now = Instant::now();
        let mut k = Keyboard::new(720, 1600, true);
        for name in [
            "esc", "tab", "home", "end", "pgup", "pgdn", "delete", "left", "down", "up", "right",
        ] {
            assert_eq!(tap(&mut k, name, now), Some(named(name)));
        }
        for (shortcut, ch) in [("^C", 'c'), ("^D", 'd'), ("^L", 'l')] {
            tap(&mut k, "alt", now);
            assert_eq!(
                tap(&mut k, shortcut, now),
                Some(Key {
                    ctrl: true,
                    ..letter(ch)
                })
            );
        }
        tap(&mut k, "ctrl", now);
        tap(&mut k, "ctrl", now);
        tap(&mut k, "alt", now);
        assert!(k.ctrl_lock && k.alt);
        assert_eq!(
            tap(&mut k, "b", now),
            Some(Key {
                ctrl: true,
                alt: true,
                ..letter('b')
            })
        );
        assert_eq!(
            tap(&mut k, "x", now),
            Some(Key {
                ctrl: true,
                ..letter('x')
            })
        );
        tap(&mut k, "ctrl", now);
        assert_eq!(tap(&mut k, "c", now), Some(letter('c')));
    }

    #[test]
    fn rollover_commits_in_down_order_and_ignores_late_lifts() {
        let mut k = Keyboard::new(720, 1600, true);
        let now = Instant::now();
        let (x, y) = point(&k, "a");
        let (u, v) = point(&k, "s");
        for first_up in [0, 1] {
            assert_eq!(k.touch_slot(0, Gesture::Down(x, y), now), (true, vec![]));
            assert_eq!(
                k.touch_slot(1, Gesture::Down(u, v), now),
                (true, vec![letter('a')])
            );
            assert!(k.touch_slot(0, Gesture::Move(u, v), now).1.is_empty());
            let mut got = Vec::new();
            for slot in [first_up, 1 - first_up] {
                got.extend(k.touch_slot(slot, Gesture::Up(u, v), now).1);
            }
            assert_eq!(got, [letter('s')]);
        }
    }

    #[test]
    fn long_presses_emit_once_with_or_without_a_timer_tick() {
        let mut k = Keyboard::new(720, 1600, true);
        let now = Instant::now();
        for (key, alt) in [
            ("q", '1'),
            ("p", '0'),
            ("a", '@'),
            ("l", ')'),
            ("z", '*'),
            ("m", '?'),
            (",", '<'),
            (".", '>'),
        ] {
            let (x, y) = point(&k, key);
            k.touch(Gesture::Down(x, y), now);
            assert_eq!(k.tick(now + LONG_PRESS - Duration::from_millis(1)), None);
            assert_eq!(k.tick(now + LONG_PRESS), Some(letter(alt)));
            assert_eq!(k.tick(now + REPEAT_DELAY), None);
            assert_eq!(k.touch(Gesture::Up(x, y), now + REPEAT_DELAY).1, None);
            k.touch(Gesture::Down(x, y), now);
            assert_eq!(
                k.touch(Gesture::Up(x, y), now + LONG_PRESS).1,
                Some(letter(alt))
            );
        }
        for key in ["left", "up", "right", "down", "delete", "backspace"] {
            let (x, y) = point(&k, key);
            k.touch(Gesture::Down(x, y), now);
            assert_eq!(k.tick(now + REPEAT_DELAY), Some(named(key)));
            assert_eq!(k.tick(now + REPEAT_DELAY + REPEAT_EVERY), Some(named(key)));
            assert!(k
                .touch(Gesture::Up(x, y), now + REPEAT_DELAY + REPEAT_EVERY)
                .1
                .is_none());
        }
    }

    #[test]
    fn space_drag_keeps_remainder_and_consumes_lift() {
        let mut k = Keyboard::new(720, 1600, true);
        let now = Instant::now();
        let (x, y) = point(&k, " ");
        k.touch_slot(4, Gesture::Down(x, y), now);
        assert!(k
            .touch_slot(4, Gesture::Move(x + TRACKPAD_STEP - 1, y), now)
            .1
            .is_empty());
        assert_eq!(
            k.touch_slot(4, Gesture::Move(x + 2 * TRACKPAD_STEP + 4, y), now)
                .1,
            [named("right"); 2]
        );
        assert_eq!(
            k.touch_slot(4, Gesture::Move(x, y), now).1,
            [named("left"); 2]
        );
        assert!(k.touch_slot(4, Gesture::Up(x, y), now).1.is_empty());
        assert_eq!(tap(&mut k, " ", now), Some(letter(' ')));
    }

    #[test]
    fn resize_rebuilds_hits_and_cancels_the_old_press() {
        let mut k = Keyboard::new(720, 1600, true);
        let now = Instant::now();
        let (x, y) = point(&k, "q");
        k.touch_slot(1, Gesture::Down(x, y), now);
        k.resize(1600, 720);
        assert_eq!(k.top(), 720 - k.height());
        assert!(k.key_at(x, y).is_none());
        assert!(k.touch_slot(1, Gesture::Up(x, y), now).1.is_empty());
        let (x, y) = point(&k, "p");
        assert!(x > 720 && y < 720);
        assert_eq!(tap(&mut k, "p", now), Some(letter('p')));
    }

    #[test]
    fn preview_pixels_follow_character_and_alternate() {
        let font = Font::parse(&crate::font::tests::tiny()).unwrap();
        let mut c = Canvas::new(720, 600, None);
        let mut k = Keyboard::new(720, 600, true);
        let now = Instant::now();
        tap(&mut k, "shift", now);
        let (x, y) = point(&k, "a");
        k.touch(Gesture::Down(x, y), now);
        let r = k.active.unwrap().rect;
        let py = r.y - (font.h as i32 + 14);
        let last_glyph_pixel = r.x + (r.w - font.w as i32) / 2 + 7;
        k.draw(&mut c, &font);
        assert_eq!(c.pixel(r.x, py), ACCENT);
        assert_eq!(c.pixel(last_glyph_pixel, py + 7), BG); // A: solid first row
        assert_eq!(k.tick(now + LONG_PRESS), Some(letter('@')));
        k.draw(&mut c, &font);
        assert_eq!(c.pixel(last_glyph_pixel, py + 7), ACCENT); // @ uses fallback glyph
        k.touch(Gesture::Up(x, y), now + LONG_PRESS);
        k.draw(&mut c, &font);
        assert_ne!(c.pixel(r.x, py), ACCENT);
    }

    #[test]
    fn text_field_edits_unicode_at_the_visible_cursor() {
        let font = Font::parse(&crate::font::tests::tiny()).unwrap();
        let mut f = TextField::new(rect(10, 0, 72, 100), "Password", true, 6);
        f.value = "aé中💡yz".into();
        assert_eq!(f.cursor(), 6);
        assert!(!f.key(letter('!')));
        // Four visible cells at the end: the second starts after 中.
        assert!(f.tap(10 + 16 + 8, 50, &font));
        assert_eq!(f.cursor(), 3);
        assert!(f.key(named("delete")));
        assert!(f.key(letter('€')));
        assert_eq!(f.value, "aé中€yz");
        f.key(named("left"));
        f.key(named("backspace"));
        assert_eq!((f.value.as_str(), f.cursor()), ("aé€yz", 2));
        f.key(named("home"));
        f.key(named("backspace"));
        f.key(named("right"));
        f.key(letter('ñ'));
        assert_eq!(f.value, "añé€yz");
        f.key(named("end"));
        f.key(named("delete"));
        assert_eq!(f.cursor(), 6);
        assert!(!f.tap(0, 0, &font));
    }

    #[test]
    fn keyboard_repeats_held_backspace() {
        let t0 = Instant::now();
        let mut k = Keyboard::new(720, 1600, false);
        let r = k.keys.iter().find(|r| r.out == "backspace").unwrap().hit;
        k.touch(Gesture::Down(r.x + 5, r.y + 5), t0);
        assert_eq!(k.tick(t0 + Duration::from_millis(100)), None);
        assert!(k.tick(t0 + Duration::from_millis(500)).is_some());
        assert_eq!(
            k.touch(Gesture::Up(r.x + 5, r.y + 5), t0).1,
            None,
            "no extra press after repeat"
        );
    }
}
