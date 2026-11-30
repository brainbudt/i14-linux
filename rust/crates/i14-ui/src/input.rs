//! Linux input events to gestures and keys, as `i14ui/inputdev.py`: finding
//! devices from sysfs, multitouch protocol B (fts_ts) and keyboard key codes.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::fs;
use std::path::Path;

pub const EV_SYN: u16 = 0;
pub const EV_KEY: u16 = 1;
pub const EV_ABS: u16 = 3;
pub const SYN_REPORT: u16 = 0;
pub const SYN_DROPPED: u16 = 3;
pub const ABS_X: u16 = 0x00;
pub const ABS_Y: u16 = 0x01;
pub const ABS_MT_SLOT: u16 = 0x2f;
pub const ABS_MT_POSITION_X: u16 = 0x35;
pub const ABS_MT_POSITION_Y: u16 = 0x36;
pub const ABS_MT_TRACKING_ID: u16 = 0x39;
pub const BTN_TOUCH: u16 = 330;
pub const KEY_POWER: u16 = 116;
pub const KEY_VOLUMEDOWN: u16 = 114;
pub const KEY_VOLUMEUP: u16 = 115;
const KEY_A: u32 = 30;
const KEY_Z: u32 = 44;

/// Size of `struct input_event` on arm64: two i64 time fields, u16 type, u16 code, i32 value.
pub const EVENT_SIZE: usize = 24;

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Event {
    pub time: f64,
    pub kind: u16,
    pub code: u16,
    pub value: i32,
}

/// Each whole event in `data` (a trailing partial event is ignored).
pub fn events(data: &[u8]) -> impl Iterator<Item = Event> + '_ {
    data.as_chunks::<EVENT_SIZE>().0.iter().map(|e| {
        let i64_at = |o: usize| i64::from_ne_bytes(e[o..o + 8].try_into().unwrap());
        Event {
            time: i64_at(0) as f64 + i64_at(8) as f64 / 1e6,
            kind: u16::from_ne_bytes([e[16], e[17]]),
            code: u16::from_ne_bytes([e[18], e[19]]),
            value: i32::from_ne_bytes(e[20..24].try_into().unwrap()),
        }
    })
}

/// Bit `n` of a sysfs capability bitmap ("40 0 1000"): 64-bit words, most significant first.
fn bit(text: &str, n: u32) -> bool {
    let words: Vec<&str> = text.split_whitespace().collect();
    let i = (n / 64) as usize;
    if i >= words.len() {
        return false;
    }
    let word = u64::from_str_radix(words[words.len() - 1 - i], 16).unwrap_or(0);
    word >> (n % 64) & 1 == 1
}

#[derive(Debug, Default, PartialEq, Eq)]
pub struct Devices {
    pub touch: Vec<String>,
    pub power: Vec<String>,
    pub keyboard: Vec<String>,
}

/// Sorts `/sys/class/input/event*` into touch screens, power keys and keyboards.
pub fn classify(sysfs: impl AsRef<Path>) -> Devices {
    let sysfs = sysfs.as_ref();
    let mut found = Devices::default();
    let Ok(dir) = fs::read_dir(sysfs) else {
        return found;
    };
    let mut names: Vec<String> = dir
        .filter_map(|d| d.ok()?.file_name().into_string().ok())
        .filter(|n| n.starts_with("event"))
        .collect();
    names.sort();
    let read = |p: &Path| {
        fs::read_to_string(p)
            .map(|s| s.trim().to_string())
            .unwrap_or_default()
    };
    for n in names {
        let dev = sysfs.join(&n).join("device");
        let name = read(&dev.join("name"));
        let abs = read(&dev.join("capabilities/abs"));
        let key = read(&dev.join("capabilities/key"));
        let path = format!("/dev/input/{n}");
        if bit(&abs, ABS_MT_POSITION_X as u32) && bit(&abs, ABS_MT_POSITION_Y as u32) {
            found.touch.push(path);
        } else if name == "mtk-kpd" || (bit(&key, KEY_POWER as u32) && !bit(&key, KEY_A)) {
            found.power.push(path);
        } else if bit(&key, KEY_A) && bit(&key, KEY_Z) {
            found.keyboard.push(path); // KEY_A and KEY_Z: a real keyboard
        }
    }
    found
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Gesture {
    Down(i32, i32),
    Move(i32, i32),
    Up(i32, i32),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SlotGesture {
    pub slot: i32,
    pub gesture: Gesture,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum VolumeButton {
    Up,
    Down,
}

/// Keypad press/release edges. Linux auto-repeat (2) is not another press.
pub fn volume_button(kind: u16, code: u16, value: i32) -> Option<(VolumeButton, bool)> {
    if kind != EV_KEY || !matches!(value, 0 | 1) {
        return None;
    }
    let button = match code {
        KEY_VOLUMEUP => VolumeButton::Up,
        KEY_VOLUMEDOWN => VolumeButton::Down,
        _ => return None,
    };
    Some((button, value == 1))
}

/// Decode Protocol B slots or single-touch ABS_X/ABS_Y + BTN_TOUCH devices.
/// `feed` follows one finger until all contacts lift. `feed_multi` reports
/// each slot independently at SYN_REPORT.
#[derive(Default)]
pub struct Touch {
    // evdev starts on slot zero. After a drop, -1 requires an explicit selection.
    slot: i32,
    slots: BTreeMap<i32, i32>,
    // Protocol B retains unchanged axes across contact lifetimes.
    last: HashMap<i32, [Option<i32>; 2]>,
    reported: BTreeMap<i32, (i32, i32, i32)>,
    // Last position of a reported contact before its ID changed in this frame.
    replaced: BTreeMap<i32, (i32, i32)>,
    starts: Vec<i32>,
    mt_device: bool,
    active: Option<(i32, i32)>,
    pos: Option<(i32, i32)>,
    wait: bool,
    dropped: bool,
    single_x: Option<i32>,
    single_y: Option<i32>,
    single_touch: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TouchCancelled;

impl Touch {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn cancel(&mut self) {
        self.slots.clear();
        self.starts.clear();
        self.reported.clear();
        self.replaced.clear();
        self.single_touch = false;
        self.active = None;
        self.pos = None;
        self.wait = false;
    }

    fn position(&self, slot: i32) -> Option<(i32, i32)> {
        let [x, y] = *self.last.get(&slot)?;
        Some((x?, y?))
    }

    fn single_report(&mut self) -> Vec<Gesture> {
        let next = self
            .single_touch
            .then_some(self.single_x.zip(self.single_y))
            .flatten();
        let prev = std::mem::replace(&mut self.pos, next);
        match (prev, next) {
            (None, Some((x, y))) => vec![Gesture::Down(x, y)],
            (Some(_), Some((x, y))) => vec![Gesture::Move(x, y)],
            (Some((x, y)), None) => vec![Gesture::Up(x, y)],
            _ => Vec::new(),
        }
    }

    /// Follow one contact. An ID replacement can release and press in one frame.
    pub fn feed(
        &mut self,
        kind: u16,
        code: u16,
        value: i32,
    ) -> Result<Vec<Gesture>, TouchCancelled> {
        if !self.frame(kind, code, value)? {
            return Ok(Vec::new());
        }
        if !self.mt_device {
            return Ok(self.single_report());
        }
        self.starts.clear();
        let mut out = Vec::new();
        let mut candidate = self.slots.first_key_value();
        if let Some((slot, id)) = self.active {
            if self.slots.get(&slot) == Some(&id) {
                if let Some((x, y)) = self.position(slot) {
                    self.pos = Some((x, y));
                    out.push(Gesture::Move(x, y));
                }
                return Ok(out);
            }
            if let Some((x, y)) = self.pos.take() {
                out.push(Gesture::Up(x, y));
            }
            self.active = None;
            candidate = self.slots.get_key_value(&slot);
            self.wait = !self.slots.is_empty() && candidate.is_none();
        }
        if self.slots.is_empty() {
            self.wait = false;
        }
        if !self.wait {
            if let Some((&slot, &id)) = candidate {
                if let Some((x, y)) = self.position(slot) {
                    self.active = Some((slot, id));
                    self.pos = Some((x, y));
                    out.push(Gesture::Down(x, y));
                }
            }
        }
        Ok(out)
    }

    pub fn feed_multi(
        &mut self,
        kind: u16,
        code: u16,
        value: i32,
    ) -> Result<Vec<SlotGesture>, TouchCancelled> {
        if !self.frame(kind, code, value)? {
            return Ok(Vec::new());
        }
        if !self.mt_device {
            return Ok(self
                .single_report()
                .into_iter()
                .map(|gesture| SlotGesture { slot: 0, gesture })
                .collect());
        }
        let mut out = Vec::new();
        self.reported.retain(|&slot, (id, x, y)| {
            let ended = self.slots.get(&slot) != Some(id) || self.replaced.contains_key(&slot);
            let [nx, ny] = self.last[&slot];
            let last = (nx.unwrap_or(*x), ny.unwrap_or(*y));
            // On a lift, final axes may come on either side of tracking ID -1.
            // On replacement, axes of the new contact belong only to its Down.
            let (nx, ny) = self.replaced.get(&slot).copied().unwrap_or(last);
            if (*x, *y) != (nx, ny) {
                out.push(SlotGesture {
                    slot,
                    gesture: Gesture::Move(nx, ny),
                });
                (*x, *y) = (nx, ny);
            }
            if ended {
                out.push(SlotGesture {
                    slot,
                    gesture: Gesture::Up(nx, ny),
                });
            }
            !ended
        });
        self.replaced.clear();
        self.starts.retain(|slot| {
            if let [Some(x), Some(y)] = self.last.get(slot).copied().unwrap_or_default() {
                self.reported.insert(*slot, (self.slots[slot], x, y));
                out.push(SlotGesture {
                    slot: *slot,
                    gesture: Gesture::Down(x, y),
                });
                false
            } else {
                true
            }
        });
        Ok(out)
    }

    fn frame(&mut self, kind: u16, code: u16, value: i32) -> Result<bool, TouchCancelled> {
        if (kind, code) == (EV_SYN, SYN_DROPPED) {
            self.cancel();
            self.last.clear();
            self.slot = -1;
            self.single_x = None;
            self.single_y = None;
            self.dropped = true;
            return Err(TouchCancelled);
        }
        if self.dropped {
            if (kind, code) == (EV_SYN, SYN_REPORT) {
                self.dropped = false;
            }
            return Ok(false);
        }
        match (kind, code) {
            (EV_ABS, ABS_MT_SLOT) => self.slot = value,
            (EV_ABS, ABS_MT_TRACKING_ID) => {
                self.mt_device = true;
                if self.slot >= 0 {
                    let slot = self.slot;
                    if self.slots.get(&slot) == Some(&value) {
                        return Ok(false);
                    }
                    if value >= 0 && self.reported.contains_key(&slot) {
                        if let Some(pos) = self.position(slot) {
                            self.replaced.entry(slot).or_insert(pos);
                        }
                    }
                    self.starts.retain(|s| *s != slot);
                    if value < 0 {
                        self.slots.remove(&slot);
                    } else {
                        self.slots.insert(slot, value);
                        self.starts.push(slot);
                    }
                }
            }
            (EV_ABS, ABS_MT_POSITION_X | ABS_MT_POSITION_Y) => {
                if self.slot >= 0 {
                    let slot = self.slot;
                    self.last.entry(slot).or_default()[usize::from(code == ABS_MT_POSITION_Y)] =
                        Some(value);
                }
            }
            (EV_ABS, ABS_X) => self.single_x = Some(value),
            (EV_ABS, ABS_Y) => self.single_y = Some(value),
            (EV_KEY, BTN_TOUCH) => self.single_touch = value != 0,
            (EV_SYN, SYN_REPORT) => return Ok(true),
            _ => {}
        }
        Ok(false)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum KeyName {
    Char(char),
    Named(&'static str),
}

/// A key press: name or character, ctrl held, alt held.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Key {
    pub name: KeyName,
    pub ctrl: bool,
    pub alt: bool,
}

impl Key {
    pub fn plain(name: KeyName) -> Self {
        Self {
            name,
            ctrl: false,
            alt: false,
        }
    }
}

/// Key codes (linux/input-event-codes.h) to characters, US layout: (plain, shifted).
fn printable(code: u16) -> Option<(char, char)> {
    const ROWS: &[(u16, &str)] = &[
        (2, "1!"),
        (3, "2@"),
        (4, "3#"),
        (5, "4$"),
        (6, "5%"),
        (7, "6^"),
        (8, "7&"),
        (9, "8*"),
        (10, "9("),
        (11, "0)"),
        (12, "-_"),
        (13, "=+"),
        (16, "qQ"),
        (17, "wW"),
        (18, "eE"),
        (19, "rR"),
        (20, "tT"),
        (21, "yY"),
        (22, "uU"),
        (23, "iI"),
        (24, "oO"),
        (25, "pP"),
        (26, "[{"),
        (27, "]}"),
        (30, "aA"),
        (31, "sS"),
        (32, "dD"),
        (33, "fF"),
        (34, "gG"),
        (35, "hH"),
        (36, "jJ"),
        (37, "kK"),
        (38, "lL"),
        (39, ";:"),
        (40, "'\""),
        (41, "`~"),
        (43, "\\|"),
        (44, "zZ"),
        (45, "xX"),
        (46, "cC"),
        (47, "vV"),
        (48, "bB"),
        (49, "nN"),
        (50, "mM"),
        (51, ",<"),
        (52, ".>"),
        (53, "/?"),
        (57, "  "),
    ];
    ROWS.iter().find(|(c, _)| *c == code).map(|(_, s)| {
        let mut it = s.chars();
        (it.next().unwrap(), it.next().unwrap())
    })
}

fn named(code: u16) -> Option<&'static str> {
    Some(match code {
        1 => "esc",
        14 => "backspace",
        15 => "tab",
        28 | 96 => "enter",
        103 => "up",
        108 => "down",
        105 => "left",
        106 => "right",
        102 => "home",
        107 => "end",
        104 => "pgup",
        109 => "pgdn",
        111 => "delete",
        _ => return None,
    })
}

const SHIFT: [u16; 2] = [42, 54];
const CTRL: [u16; 2] = [29, 97];
const ALT: [u16; 2] = [56, 100];
const CAPS: u16 = 58;

/// A hardware keyboard's events to keys.
#[derive(Default)]
pub struct Keyboard {
    dropped: bool,
    held: BTreeSet<u16>,
    caps: bool,
}

impl Keyboard {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn feed(&mut self, kind: u16, code: u16, value: i32) -> Option<Key> {
        if (kind, code) == (EV_SYN, SYN_DROPPED) {
            self.dropped = true;
        }
        if self.dropped {
            if (kind, code) == (EV_SYN, SYN_REPORT) {
                self.held.clear();
                self.dropped = false;
            }
            return None;
        }
        if kind != EV_KEY {
            return None;
        }
        if SHIFT.contains(&code) || CTRL.contains(&code) || ALT.contains(&code) {
            if value != 0 {
                self.held.insert(code);
            } else {
                self.held.remove(&code);
            }
            return None;
        }
        if value == 0 {
            return None;
        }
        if code == CAPS {
            if value == 1 {
                self.caps = !self.caps;
            }
            return None;
        }
        let any = |set: &[u16]| set.iter().any(|c| self.held.contains(c));
        let (ctrl, alt) = (any(&CTRL), any(&ALT));
        if let Some(n) = named(code) {
            return Some(Key {
                name: KeyName::Named(n),
                ctrl,
                alt,
            });
        }
        let (plain, shifted) = printable(code)?;
        let mut shift = any(&SHIFT);
        if plain.is_alphabetic() {
            shift ^= self.caps;
        }
        Some(Key {
            name: KeyName::Char(if shift { shifted } else { plain }),
            ctrl,
            alt,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::Gesture::{Down, Move, Up};
    use super::*;

    type Raw = (u16, u16, i32);

    fn mt(slot: Option<i32>, tid: Option<i32>, x: Option<i32>, y: Option<i32>) -> Vec<Raw> {
        let mut ev = Vec::new();
        if let Some(s) = slot {
            ev.push((EV_ABS, 0x2f, s));
        }
        if let Some(t) = tid {
            ev.push((EV_ABS, 0x39, t));
        }
        if let Some(x) = x {
            ev.push((EV_ABS, 0x35, x));
        }
        if let Some(y) = y {
            ev.push((EV_ABS, 0x36, y));
        }
        ev.push((EV_SYN, 0, 0));
        ev
    }

    fn gestures(t: &mut Touch, frames: &[Vec<Raw>]) -> Vec<Gesture> {
        frames
            .iter()
            .flatten()
            .flat_map(|&(k, c, v)| t.feed(k, c, v).unwrap())
            .collect()
    }

    const N: Option<i32> = None;

    #[test]
    fn tap_and_drag() {
        let mut t = Touch::new();
        let got = gestures(
            &mut t,
            &[
                mt(Some(0), Some(5), Some(100), Some(200)),
                mt(N, N, Some(110), N),
                mt(N, N, N, Some(260)),
                mt(N, Some(-1), N, N),
            ],
        );
        assert_eq!(
            got,
            [Down(100, 200), Move(110, 200), Move(110, 260), Up(110, 260)]
        );
    }

    #[test]
    fn second_finger_is_ignored_until_all_lift() {
        let mut t = Touch::new();
        let got = gestures(
            &mut t,
            &[
                mt(Some(0), Some(1), Some(10), Some(10)),
                mt(Some(1), Some(2), Some(500), Some(500)),
                mt(Some(0), Some(-1), N, N),
                mt(Some(1), N, Some(510), Some(510)),
                mt(Some(1), Some(-1), N, N),
                mt(Some(0), Some(3), Some(50), Some(60)),
                mt(Some(0), Some(-1), N, N),
            ],
        );
        assert_eq!(
            got,
            [
                Down(10, 10),
                Move(10, 10),
                Up(10, 10),
                Down(50, 60),
                Up(50, 60)
            ]
        );
    }

    #[test]
    fn unchanged_coordinates_are_not_resent() {
        let mut t = Touch::new();
        let got = gestures(
            &mut t,
            &[
                mt(Some(0), Some(1), Some(151), Some(1370)),
                mt(Some(0), Some(-1), N, N),
                mt(Some(0), Some(2), Some(54), N),
                mt(Some(0), Some(-1), N, N),
                mt(Some(0), Some(3), N, N),
                mt(Some(0), Some(-1), N, N),
            ],
        );
        assert_eq!(
            got,
            [
                Down(151, 1370),
                Up(151, 1370),
                Down(54, 1370),
                Up(54, 1370),
                Down(54, 1370),
                Up(54, 1370)
            ]
        );
    }

    #[test]
    fn dropped_events_end_the_gesture() {
        let mut t = Touch::new();
        assert_eq!(
            gestures(&mut t, &[mt(Some(0), Some(1), Some(10), Some(10))]),
            [Down(10, 10)]
        );
        assert_eq!(t.feed(EV_SYN, SYN_DROPPED, 0), Err(TouchCancelled));
        assert!(gestures(
            &mut t,
            &[
                mt(Some(1), Some(4), Some(20), Some(10)),
                mt(N, Some(4), Some(90), Some(80)),
                mt(Some(0), Some(5), Some(20), N)
            ]
        )
        .is_empty());
        assert_eq!(gestures(&mut t, &[mt(N, N, N, Some(30))]), [Down(20, 30)]);
    }

    #[test]
    fn cancel_keeps_skipping_a_damaged_frame() {
        let mut t = Touch::new();
        assert_eq!(t.feed(EV_SYN, 3, 0), Err(TouchCancelled));
        t.cancel();
        assert_eq!(
            gestures(
                &mut t,
                &[vec![(EV_ABS, 0x39, 5), (EV_ABS, 0x35, 7), (EV_SYN, 0, 0)]]
            ),
            []
        );
    }

    #[test]
    fn screen_off_cancel_keeps_positions() {
        let mut t = Touch::new();
        gestures(&mut t, &[mt(Some(0), Some(1), Some(100), Some(100))]);
        t.cancel();
        let got = gestures(
            &mut t,
            &[
                mt(Some(0), Some(2), Some(300), Some(300)),
                mt(Some(0), Some(-1), N, N),
            ],
        );
        assert_eq!(got, [Down(300, 300), Up(300, 300)]);
        t.cancel();
        assert_eq!(
            gestures(&mut t, &[mt(Some(0), Some(3), Some(54), N)]),
            [Down(54, 300)]
        );
    }

    #[test]
    fn replacement_is_a_new_press_in_single_contact_mode() {
        assert_eq!(
            gestures(
                &mut Touch::new(),
                &[
                    mt(Some(0), Some(5), Some(10), Some(20)),
                    mt(N, Some(6), Some(30), N)
                ]
            ),
            [Down(10, 20), Up(10, 20), Down(30, 20)]
        );
    }

    #[test]
    fn final_position_precedes_lift() {
        for lift_first in [false, true] {
            let mut t = Touch::new();
            let mut raw = mt(Some(0), Some(5), Some(10), Some(20));
            let lift = (EV_ABS, ABS_MT_TRACKING_ID, -1);
            if lift_first {
                raw.push(lift);
            }
            raw.extend([
                (EV_ABS, ABS_MT_POSITION_X, 50),
                (EV_ABS, ABS_MT_POSITION_Y, 60),
            ]);
            if !lift_first {
                raw.push(lift);
            }
            raw.push((EV_SYN, SYN_REPORT, 0));
            let got: Vec<_> = raw
                .into_iter()
                .flat_map(|(k, c, v)| t.feed_multi(k, c, v).unwrap())
                .map(|s| s.gesture)
                .collect();
            assert_eq!(got, [Down(10, 20), Move(50, 60), Up(50, 60)]);
        }
    }

    #[test]
    fn short_lived_replacement_cannot_move_the_previous_release() {
        let mut t = Touch::new();
        let mut raw = mt(Some(0), Some(5), Some(10), Some(20));
        raw.extend([
            (EV_ABS, ABS_MT_TRACKING_ID, 6),
            (EV_ABS, ABS_MT_POSITION_X, 90),
            (EV_ABS, ABS_MT_TRACKING_ID, -1),
            (EV_SYN, SYN_REPORT, 0),
        ]);
        let got: Vec<_> = raw
            .into_iter()
            .flat_map(|(k, c, v)| t.feed_multi(k, c, v).unwrap())
            .map(|s| s.gesture)
            .collect();
        assert_eq!(got, [Down(10, 20), Up(10, 20)]);
    }

    #[test]
    fn single_touch_drop_needs_both_axes_again() {
        let mut touch = Touch::new();
        let mut frame = |raw: &[Raw]| -> Result<Vec<SlotGesture>, TouchCancelled> {
            let mut out = Vec::new();
            for &(k, c, v) in raw {
                out.extend(touch.feed_multi(k, c, v)?);
            }
            Ok(out)
        };
        assert_eq!(
            frame(&[
                (EV_KEY, BTN_TOUCH, 1),
                (EV_ABS, ABS_X, 10),
                (EV_ABS, ABS_Y, 20),
                (EV_SYN, SYN_REPORT, 0)
            ])
            .unwrap()[0]
                .gesture,
            Down(10, 20)
        );
        assert_eq!(frame(&[(EV_SYN, SYN_DROPPED, 0)]), Err(TouchCancelled));
        assert!(frame(&[
            (EV_ABS, ABS_Y, 50),
            (EV_SYN, SYN_REPORT, 0),
            (EV_KEY, BTN_TOUCH, 1),
            (EV_ABS, ABS_X, 30),
            (EV_SYN, SYN_REPORT, 0)
        ])
        .unwrap()
        .is_empty());
        assert_eq!(
            frame(&[(EV_ABS, ABS_Y, 42), (EV_SYN, SYN_REPORT, 0)]).unwrap()[0].gesture,
            Down(30, 42)
        );
    }

    #[test]
    fn keyboard_drop_clears_held_modifiers_and_skips_damaged_frame() {
        let mut k = Keyboard::new();
        for code in [SHIFT[0], CTRL[0], ALT[0]] {
            k.feed(EV_KEY, code, 1);
        }
        k.feed(EV_SYN, SYN_DROPPED, 0);
        assert_eq!(k.feed(EV_KEY, 30, 1), None);
        k.feed(EV_SYN, SYN_REPORT, 0);
        assert_eq!(k.feed(EV_KEY, 30, 1), Some(Key::plain(KeyName::Char('a'))));
    }

    #[test]
    fn single_touch_device() {
        let mut t = Touch::new();
        let got = gestures(
            &mut t,
            &[
                vec![
                    (EV_ABS, 0, 5),
                    (EV_ABS, 1, 6),
                    (EV_KEY, 330, 1),
                    (EV_SYN, 0, 0),
                ],
                vec![(EV_KEY, 330, 0), (EV_SYN, 0, 0)],
            ],
        );
        assert_eq!(got, [Down(5, 6), Up(5, 6)]);
    }

    #[test]
    fn multi_reports_independent_contacts_in_press_order() {
        let mut t = Touch::new();
        let mut frame = |raw: Vec<Raw>| {
            raw.into_iter()
                .flat_map(|(k, c, v)| t.feed_multi(k, c, v).unwrap())
                .map(|g| (g.slot, g.gesture))
                .collect::<Vec<_>>()
        };
        let mut both = mt(Some(2), Some(91), Some(40), Some(60));
        both.pop();
        both.extend(mt(Some(0), Some(92), Some(7), Some(8)));
        assert_eq!(frame(both), [(2, Down(40, 60)), (0, Down(7, 8))]);
        assert_eq!(frame(mt(Some(2), N, Some(45), N)), [(2, Move(45, 60))]);
        assert!(frame(mt(N, N, N, N)).is_empty());
        assert_eq!(frame(mt(Some(0), Some(-1), N, N)), [(0, Up(7, 8))]);
        assert_eq!(frame(mt(N, Some(93), N, Some(9))), [(0, Down(7, 9))]);
        assert_eq!(
            frame(mt(N, Some(94), Some(11), N)),
            [(0, Up(7, 9)), (0, Down(11, 9))]
        );
        assert_eq!(t.feed_multi(EV_SYN, SYN_DROPPED, 0), Err(TouchCancelled));
        for (k, c, v) in mt(Some(0), Some(95), Some(5), Some(5))
            .into_iter()
            .chain(mt(Some(2), Some(95), N, N))
        {
            assert!(t.feed_multi(k, c, v).unwrap().is_empty());
        }
        t.cancel();
        assert!(t.feed_multi(EV_SYN, SYN_REPORT, 0).unwrap().is_empty());
    }

    #[test]
    fn multi_supports_single_touch_and_ignores_mt_device_compat_events() {
        let mut t = Touch::new();
        let mut frame = |raw: Vec<Raw>| {
            raw.into_iter()
                .flat_map(|(k, c, v)| t.feed_multi(k, c, v).unwrap())
                .map(|g| (g.slot, g.gesture))
                .collect::<Vec<_>>()
        };
        assert_eq!(
            frame(vec![
                (EV_KEY, BTN_TOUCH, 1),
                (EV_ABS, ABS_X, 10),
                (EV_ABS, ABS_Y, 20),
                (EV_SYN, SYN_REPORT, 0)
            ]),
            [(0, Down(10, 20))]
        );
        assert_eq!(
            frame(vec![(EV_KEY, BTN_TOUCH, 0), (EV_SYN, SYN_REPORT, 0)]),
            [(0, Up(10, 20))]
        );
        let mut raw = vec![(EV_KEY, BTN_TOUCH, 1)];
        raw.extend(mt(Some(7), Some(44), Some(15), Some(20)));
        assert_eq!(frame(raw), [(7, Down(15, 20))]);
        assert_eq!(frame(mt(N, Some(-1), N, N)), [(7, Up(15, 20))]);
        assert!(frame(mt(N, N, N, N)).is_empty());
    }

    #[test]
    fn volume_buttons_only_report_edges() {
        for (code, button) in [
            (KEY_VOLUMEUP, VolumeButton::Up),
            (KEY_VOLUMEDOWN, VolumeButton::Down),
        ] {
            assert_eq!(volume_button(EV_KEY, code, 1), Some((button, true)));
            assert_eq!(volume_button(EV_KEY, code, 0), Some((button, false)));
            assert_eq!(volume_button(EV_KEY, code, 2), None);
            assert_eq!(volume_button(EV_ABS, code, 1), None);
        }
        assert_eq!(volume_button(EV_KEY, KEY_POWER, 1), None);
    }

    #[test]
    fn classify_from_sysfs() {
        let d = std::env::temp_dir().join(format!("i14-classify-{}", std::process::id()));
        let _ = fs::remove_dir_all(&d);
        let dev = |n: &str, name: &str, abs: &str, key: &str| {
            let p = d.join(n).join("device").join("capabilities");
            fs::create_dir_all(&p).unwrap();
            fs::write(p.parent().unwrap().join("name"), format!("{name}\n")).unwrap();
            fs::write(p.join("abs"), format!("{abs}\n")).unwrap();
            fs::write(p.join("key"), format!("{key}\n")).unwrap();
        };
        dev("event1", "mtk-kpd", "0", "1c000000000000 0");
        dev(
            "event5",
            "fts_ts",
            "661800000000000",
            "400 0 0 0 10168000000000 4d04081460000",
        );
        dev(
            "event7",
            "BT keyboard",
            "0",
            &format!("{:x}", (1u64 << 30) | (1u64 << 44)),
        );
        dev("event3", "m_alsps_input", "101", "0");
        let found = classify(&d);
        let _ = fs::remove_dir_all(&d);
        assert_eq!(
            found,
            Devices {
                touch: vec!["/dev/input/event5".into()],
                power: vec!["/dev/input/event1".into()],
                keyboard: vec!["/dev/input/event7".into()],
            }
        );
    }

    #[test]
    fn hardware_keyboard() {
        let mut k = Keyboard::new();
        let mut feed = |code: u16, v: i32| k.feed(EV_KEY, code, v);
        let ch = |c: char, ctrl: bool| {
            Some(Key {
                name: KeyName::Char(c),
                ctrl,
                alt: false,
            })
        };
        assert_eq!(feed(30, 1), ch('a', false));
        feed(42, 1);
        assert_eq!(feed(30, 1), ch('A', false));
        assert_eq!(feed(2, 1), ch('!', false));
        feed(42, 0);
        feed(29, 1);
        assert_eq!(feed(46, 1), ch('c', true));
        feed(29, 0);
        assert_eq!(feed(103, 1), Some(Key::plain(KeyName::Named("up"))));
        assert_eq!(feed(30, 0), None);
        feed(58, 1);
        assert_eq!(feed(30, 1), ch('A', false));
    }

    #[test]
    fn decodes_raw_events() {
        let mut raw = Vec::new();
        raw.extend_from_slice(&3i64.to_ne_bytes());
        raw.extend_from_slice(&500_000i64.to_ne_bytes());
        raw.extend_from_slice(&3u16.to_ne_bytes());
        raw.extend_from_slice(&0x35u16.to_ne_bytes());
        raw.extend_from_slice(&(-7i32).to_ne_bytes());
        raw.extend_from_slice(&[0; 5]); // partial trailing event
        let got: Vec<_> = events(&raw).collect();
        assert_eq!(
            got,
            [Event {
                time: 3.5,
                kind: 3,
                code: 0x35,
                value: -7
            }]
        );
    }
}
