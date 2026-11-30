//! Local Alpine package management, VPNs and the flashlight.

use std::collections::BTreeSet;
use std::fs;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::mpsc;
use std::time::Duration;
#[cfg(test)]
use std::time::Instant;

use crate::app::BAR_H;
use crate::canvas::Canvas;
use crate::font::Font;
use crate::input::{Gesture, Key, KeyName};
use crate::widgets::{self as w, rect, Button, Item, Keyboard, ListView, Rect, TextField};

pub struct AppTemplate {
    pub pkg: &'static str,
    pub title: &'static str,
    pub description: &'static str,
    pub openrc_service: Option<&'static str>,
}

const fn template(
    pkg: &'static str,
    title: &'static str,
    description: &'static str,
    openrc_service: Option<&'static str>,
) -> AppTemplate {
    AppTemplate {
        pkg,
        title,
        description,
        openrc_service,
    }
}

pub const TEMPLATES: &[AppTemplate] = &[
    template(
        "caddy",
        "Caddy",
        "Webserver en reverse proxy",
        Some("caddy"),
    ),
    template(
        "mosquitto",
        "Mosquitto",
        "MQTT-broker voor berichten tussen apparaten",
        Some("mosquitto"),
    ),
    template(
        "syncthing",
        "Syncthing",
        "Synchroniseert bestanden tussen apparaten",
        Some("syncthing"),
    ),
    template(
        "tailscale",
        "Tailscale",
        "Verbindt apparaten via een mesh-VPN",
        Some("tailscale"),
    ),
    template(
        "wireguard-tools",
        "WireGuard",
        "Beheer van WireGuard-tunnels",
        None,
    ),
    template("htop", "htop", "Bekijk processen en geheugengebruik", None),
    template("tmux", "tmux", "Beheer meerdere terminalsessies", None),
    template("nano", "nano", "Teksteditor voor de terminal", None),
    template("curl", "curl", "Haal gegevens op via HTTP", None),
    template("git", "Git", "Versiebeheer voor bestanden", None),
    template(
        "openssh-sftp-server",
        "OpenSSH SFTP",
        "Bestandsbeheer via SFTP",
        None,
    ),
];

pub fn validate_pkg_name(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= 80
        && !value.starts_with('-')
        && value
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"._+-".contains(&b))
}

fn checked_name(value: &str) -> io::Result<&str> {
    validate_pkg_name(value)
        .then_some(value)
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "Ongeldige pakketnaam"))
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ApkPackage {
    pub name: String,
    pub version: String,
    pub description: String,
}

pub fn parse_apk_info(output: &str) -> BTreeSet<String> {
    output
        .lines()
        .map(str::trim)
        .filter(|s| validate_pkg_name(s))
        .map(str::to_owned)
        .collect()
}

pub fn parse_apk_search(output: &str) -> Vec<ApkPackage> {
    output
        .lines()
        .filter_map(|line| {
            let (id, description) = line.trim().split_once(" - ").unwrap_or((line.trim(), ""));
            // A revision (-r0 etc.) belongs to the version. Names may themselves contain -2.
            let base = id
                .rsplit_once("-r")
                .filter(|(_, r)| !r.is_empty() && r.bytes().all(|b| b.is_ascii_digit()))
                .map_or(id, |(base, _)| base);
            let (name, upstream) = base.rsplit_once('-')?;
            if !validate_pkg_name(name)
                || !upstream.as_bytes().first()?.is_ascii_digit()
                || !upstream
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b"._+".contains(&b))
            {
                return None;
            }
            Some(ApkPackage {
                name: name.into(),
                version: id[name.len() + 1..].into(),
                description: description.into(),
            })
        })
        .take(100)
        .collect()
}

pub trait ApkApi: Send {
    fn installed_packages(&self) -> io::Result<BTreeSet<String>>;
    fn search(&self, query: &str) -> io::Result<Vec<ApkPackage>>;
    fn install(&self, pkg: &str) -> io::Result<String>;
    fn remove(&self, pkg: &str) -> io::Result<String>;
    fn update_index(&self) -> io::Result<String>;
}

fn operation_timeout(program: &str, args: &[&str]) -> Duration {
    Duration::from_secs(match (program, args.first().copied()) {
        ("apk", Some("add" | "del" | "update")) => 120,
        ("rc-service" | "wg-quick", _) | ("tailscale", Some("up" | "down")) => 30,
        _ => 10,
    })
}

fn run(program: &str, args: &[&str]) -> io::Result<String> {
    let out = crate::services::bounded_output(
        Command::new(program).current_dir("/").args(args),
        operation_timeout(program, args),
        crate::services::CAPTURE_LIMIT,
    )?;
    if !out.status.success() {
        return Err(io::Error::other(match out.status.code() {
            Some(code) => format!("{program} mislukt (code {code})"),
            None => format!("{program} onderbroken"),
        }));
    }
    Ok(String::from_utf8_lossy(&out.stdout).into_owned())
}

#[derive(Default)]
pub struct LinuxApkApi;
impl ApkApi for LinuxApkApi {
    fn installed_packages(&self) -> io::Result<BTreeSet<String>> {
        Ok(parse_apk_info(&run("apk", &["info"])?))
    }
    fn search(&self, query: &str) -> io::Result<Vec<ApkPackage>> {
        Ok(parse_apk_search(&run(
            "apk",
            &["search", "-v", checked_name(query)?],
        )?))
    }
    fn install(&self, pkg: &str) -> io::Result<String> {
        run("apk", &["add", "--no-progress", checked_name(pkg)?])
    }
    fn remove(&self, pkg: &str) -> io::Result<String> {
        run("apk", &["del", "--no-progress", checked_name(pkg)?])
    }
    fn update_index(&self) -> io::Result<String> {
        run("apk", &["update"])
    }
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum VpnKind {
    #[default]
    None,
    Tailscale,
    WireGuard,
}

#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct VpnStatus {
    pub kind: VpnKind,
    pub active: bool,
    pub interface: String,
    pub ip: Option<String>,
    pub detail: String,
}

pub trait VpnApi: Send {
    fn status(&self) -> VpnStatus;
    fn set_active(&self, kind: VpnKind, on: bool) -> io::Result<String>;
    fn toggle(&self, shown: &VpnStatus) -> io::Result<String> {
        self.set_active(shown.kind, !shown.active)
    }

    /// Both tunnels can coexist. Simple backends can expose a single tunnel.
    fn statuses(&self) -> Vec<VpnStatus> {
        vec![self.status()]
    }
}

fn tailscale_status(json: &str) -> Option<VpnStatus> {
    let data: serde_json::Value = serde_json::from_str(json).ok()?;
    let state = data["BackendState"].as_str()?;
    let ip = data["TailscaleIPs"]
        .as_array()
        .and_then(|ips| ips.iter().find_map(|ip| ip.as_str()))
        .map(String::from);
    Some(VpnStatus {
        kind: VpnKind::Tailscale,
        active: state == "Running",
        interface: "tailscale0".into(),
        ip,
        detail: match state {
            "Running" => "Verbonden",
            "Stopped" => "Uitgeschakeld",
            "NeedsLogin" => "Aanmelden vereist",
            "NeedsMachineAuth" => "Goedkeuring vereist",
            "Starting" => "Bezig met verbinden",
            _ => "Status onbekend",
        }
        .into(),
    })
}

fn valid_interface(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= 15
        && !s.starts_with('-')
        && s != "."
        && s != ".."
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"_=+.-".contains(&b))
}

#[derive(Default)]
pub struct LinuxVpnApi;
impl LinuxVpnApi {
    fn tailscale(&self) -> Option<VpnStatus> {
        // A stopped or unauthenticated daemon can return JSON with a nonzero exit code.
        if let Ok(out) = crate::services::bounded_output(
            Command::new("tailscale").args(["status", "--json"]),
            Duration::from_secs(10),
            crate::services::CAPTURE_LIMIT,
        ) {
            if let Some(status) = tailscale_status(&String::from_utf8_lossy(&out.stdout)) {
                return Some(status);
            }
        }
        let active = Path::new("/sys/class/net/tailscale0").exists();
        (active || Path::new("/usr/bin/tailscale").exists()).then(|| VpnStatus {
            kind: VpnKind::Tailscale,
            active,
            interface: "tailscale0".into(),
            ip: None,
            detail: if active {
                "Netwerkinterface aanwezig"
            } else {
                "Dienst niet bereikbaar"
            }
            .into(),
        })
    }

    fn wireguard(&self) -> Option<VpnStatus> {
        let interfaces = run("wg", &["show", "interfaces"]).unwrap_or_default();
        let live: BTreeSet<_> = interfaces
            .split_whitespace()
            .filter(|s| valid_interface(s))
            .collect();
        let mut configs = BTreeSet::new();
        if let Ok(entries) = fs::read_dir("/etc/wireguard") {
            for entry in entries.flatten() {
                if let Some(name) = entry
                    .file_name()
                    .to_str()
                    .and_then(|s| s.strip_suffix(".conf"))
                    .filter(|s| valid_interface(s))
                {
                    configs.insert(name.to_owned());
                }
            }
        }
        let interface = live
            .iter()
            .copied()
            .find(|s| configs.contains(*s))
            .or_else(|| live.first().copied())
            .or_else(|| {
                configs
                    .get("wg0")
                    .or_else(|| configs.first())
                    .map(String::as_str)
            })?;
        let active = live.contains(interface);
        Some(VpnStatus {
            kind: VpnKind::WireGuard,
            active,
            interface: interface.into(),
            ip: None,
            detail: if active {
                "Tunnel actief"
            } else {
                "Tunnel uitgeschakeld"
            }
            .into(),
        })
    }
}
fn set_wireguard(interface: &str, on: bool) -> io::Result<String> {
    if !valid_interface(interface) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "Ongeldige interfacenaam",
        ));
    }
    run("wg-quick", &[if on { "up" } else { "down" }, interface])
}

impl VpnApi for LinuxVpnApi {
    fn toggle(&self, shown: &VpnStatus) -> io::Result<String> {
        // The set of interfaces may change between drawing the card and tapping it.
        if shown.kind == VpnKind::WireGuard {
            set_wireguard(&shown.interface, !shown.active)
        } else {
            self.set_active(shown.kind, !shown.active)
        }
    }

    fn status(&self) -> VpnStatus {
        let statuses = self.statuses();
        statuses
            .iter()
            .find(|s| s.active)
            .or(statuses.first())
            .cloned()
            .unwrap_or_default()
    }
    fn statuses(&self) -> Vec<VpnStatus> {
        [self.tailscale(), self.wireguard()]
            .into_iter()
            .flatten()
            .collect()
    }
    fn set_active(&self, kind: VpnKind, on: bool) -> io::Result<String> {
        match kind {
            VpnKind::Tailscale if on => {
                if Path::new("/etc/init.d/tailscale").exists() {
                    run("rc-service", &["tailscale", "start"])?;
                }
                // Bound interactive sign-in so a missing login cannot keep the worker busy forever.
                run("tailscale", &["up", "--timeout=15s"])
            }
            VpnKind::Tailscale => run("tailscale", &["down"]),
            VpnKind::WireGuard => {
                let status = self
                    .wireguard()
                    .ok_or_else(|| io::Error::other("Geen WireGuard-configuratie gevonden"))?;
                set_wireguard(&status.interface, on)
            }
            VpnKind::None => Err(io::Error::other("Geen VPN gekozen")),
        }
    }
}

pub trait TorchApi {
    fn available(&self) -> bool;
    fn is_on(&self) -> bool;
    fn set_on(&mut self, on: bool) -> io::Result<()>;
}

pub struct SysfsTorchApi {
    led: Option<(PathBuf, u32)>,
}

fn brightness(path: &Path) -> Option<u32> {
    fs::read_to_string(path).ok()?.trim().parse().ok()
}

impl Default for SysfsTorchApi {
    fn default() -> Self {
        Self::new()
    }
}
impl SysfsTorchApi {
    pub fn new() -> Self {
        Self::discover("/sys/class/leds")
    }
    pub fn discover(root: impl AsRef<Path>) -> Self {
        let mut leds = Vec::new();
        if let Ok(entries) = fs::read_dir(root) {
            for entry in entries.flatten() {
                let name = entry.file_name().to_string_lossy().to_ascii_lowercase();
                if name.contains("torch") || name.contains("flash") {
                    leds.push((!name.contains("torch"), entry.path()));
                }
            }
        }
        leds.sort();
        let led = leds.into_iter().find_map(|(_, dir)| {
            let max = brightness(&dir.join("max_brightness")).filter(|n| *n > 0)?;
            let path = dir.join("brightness");
            brightness(&path).map(|_| (path, max))
        });
        Self { led }
    }
}
impl TorchApi for SysfsTorchApi {
    fn available(&self) -> bool {
        self.led
            .as_ref()
            .is_some_and(|(p, _)| brightness(p).is_some())
    }
    fn is_on(&self) -> bool {
        self.led
            .as_ref()
            .and_then(|(p, _)| brightness(p))
            .is_some_and(|n| n > 0)
    }
    fn set_on(&mut self, on: bool) -> io::Result<()> {
        let (path, max) = self
            .led
            .as_ref()
            .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "Zaklamp niet beschikbaar"))?;
        let mut file = fs::OpenOptions::new()
            .write(true)
            .truncate(true)
            .open(path)?;
        file.write_all(format!("{}\n", if on { *max } else { 0 }).as_bytes())
    }
}

enum Job {
    Refresh,
    Search(String),
    Package { name: String, remove: bool },
    Index,
    Vpn(VpnStatus),
}

#[derive(Default)]
struct Reply {
    message: String,
    installed: Option<io::Result<BTreeSet<String>>>,
    results: Option<Vec<ApkPackage>>,
    vpns: Option<Vec<VpnStatus>>,
}

impl Job {
    fn run(self, apk: &dyn ApkApi, vpn: &dyn VpnApi) -> Reply {
        let mut reply = Reply::default();
        match self {
            Self::Refresh => {
                reply.installed = Some(apk.installed_packages());
                reply.vpns = Some(vpn.statuses());
            }
            Self::Search(query) => match apk.search(&query) {
                Ok(found) => {
                    reply.message = format!("Gevonden pakketten: {}", found.len());
                    reply.results = Some(found);
                }
                Err(e) => reply.message = format!("Zoeken mislukt: {e}"),
            },
            Self::Package { name, remove } => {
                let result = if remove {
                    apk.remove(&name)
                } else {
                    apk.install(&name)
                };
                reply.message = match result {
                    Ok(_) if remove => format!("{name} verwijderd"),
                    Ok(_) => format!("{name} geïnstalleerd"),
                    Err(e) => format!("Pakketwijziging mislukt: {e}"),
                };
                reply.installed = Some(apk.installed_packages());
                reply.vpns = Some(vpn.statuses());
            }
            Self::Index => {
                reply.message = match apk.update_index() {
                    Ok(_) => "Pakketindex bijgewerkt".into(),
                    Err(e) => format!("Bijwerken mislukt: {e}"),
                }
            }
            Self::Vpn(shown) => {
                reply.message = vpn
                    .toggle(&shown)
                    .err()
                    .map(|e| format!("VPN wijzigen mislukt: {e}"))
                    .unwrap_or_default();
                reply.vpns = Some(vpn.statuses());
            }
        }
        reply
    }
}

#[derive(Clone, Copy, Eq, PartialEq)]
enum Tab {
    Templates,
    Search,
    Extras,
}

#[derive(Clone, Copy, Eq, PartialEq)]
enum Action {
    Tab(Tab),
    Index,
    Search,
    Keyboard,
    Package,
    Vpn(VpnKind),
    Torch,
}

pub struct AppsPage {
    width: i32,
    height: i32,
    tab: Tab,
    buttons: Vec<(Action, Button)>,
    list: ListView,
    field: TextField,
    keys: Keyboard,
    show_keys: bool,
    selected: Option<String>,
    installed: Option<BTreeSet<String>>,
    results: Vec<ApkPackage>,
    vpns: Vec<VpnStatus>,
    torch: Box<dyn TorchApi>,
    jobs: mpsc::Sender<Job>,
    replies: mpsc::Receiver<Reply>,
    busy: bool,
    message: String,
    message_y: i32,
}

impl AppsPage {
    pub fn new(
        width: i32,
        height: i32,
        apk: Box<dyn ApkApi>,
        vpn: Box<dyn VpnApi>,
        torch: Box<dyn TorchApi>,
    ) -> Self {
        let (jobs, work) = mpsc::channel::<Job>();
        let (done, replies) = mpsc::channel();
        std::thread::spawn(move || {
            for job in work {
                if done.send(job.run(apk.as_ref(), vpn.as_ref())).is_err() {
                    break;
                }
            }
        });
        let mut page = Self {
            width,
            height,
            tab: Tab::Templates,
            buttons: Vec::new(),
            list: ListView::new(rect(0, 0, 0, 0)),
            field: TextField::new(rect(0, 0, 0, 0), "Pakketnaam", false, 80),
            keys: Keyboard::new(width, height, false),
            show_keys: true,
            selected: None,
            installed: None,
            results: Vec::new(),
            vpns: Vec::new(),
            torch,
            jobs,
            replies,
            busy: false,
            message: String::new(),
            message_y: 0,
        };
        page.refresh();
        page
    }

    pub fn resize(&mut self, w: i32, h: i32) {
        if (self.width, self.height) != (w, h) {
            self.width = w;
            self.height = h;
            self.keys = Keyboard::new(w, h, false);
            self.layout();
        }
    }

    pub fn refresh(&mut self) {
        self.start(Job::Refresh, "Status ophalen…");
    }

    fn start(&mut self, job: Job, message: &str) {
        if self.busy {
            return;
        }
        self.busy = self.jobs.send(job).is_ok();
        self.message = if self.busy {
            message
        } else {
            "Achtergronddienst gestopt"
        }
        .into();
        self.layout();
    }

    fn poll(&mut self) -> bool {
        if !self.busy {
            return false;
        }
        match self.replies.try_recv() {
            Ok(reply) => {
                self.message = reply.message;
                if let Some(installed) = reply.installed {
                    match installed {
                        Ok(packages) => self.installed = Some(packages),
                        Err(_) => {
                            self.installed = None;
                            self.selected = None;
                            if self.message.is_empty() {
                                self.message = "Kan geïnstalleerde pakketten niet ophalen".into();
                            }
                        }
                    }
                }
                if let Some(results) = reply.results {
                    self.results = results;
                    self.show_keys = false;
                }
                if let Some(statuses) = reply.vpns {
                    self.vpns = statuses;
                }
            }
            Err(mpsc::TryRecvError::Empty) => return false,
            Err(mpsc::TryRecvError::Disconnected) => {
                self.message = "Achtergronddienst gestopt".into()
            }
        }
        self.busy = false;
        self.layout();
        true
    }

    fn add(&mut self, action: Action, area: Rect, label: &str) {
        let mut button = Button::new(area, label);
        if action == Action::Tab(self.tab) {
            button.fg = w::ACCENT;
        }
        self.buttons.push((action, button));
    }

    fn status(&self, kind: VpnKind) -> Option<&VpnStatus> {
        self.vpns.iter().find(|s| s.kind == kind)
    }

    fn layout(&mut self) {
        let w = self.width;
        let h = self.height;
        let gap = 6;
        let row = ((h - BAR_H) / 10).clamp(40, 76);
        let mut y = BAR_H + gap;
        self.buttons.clear();
        self.list.start = None;
        self.list.pressed = None;
        for (i, (tab, label)) in [
            (Tab::Templates, "Sjablonen"),
            (Tab::Search, "Zoeken"),
            (Tab::Extras, "VPN & Extra"),
        ]
        .into_iter()
        .enumerate()
        {
            let x = w * i as i32 / 3;
            self.add(
                Action::Tab(tab),
                rect(x + gap, y, w * (i as i32 + 1) / 3 - x - gap, row),
                label,
            );
        }
        y += row + gap;
        match self.tab {
            Tab::Extras => {
                for (kind, label) in [
                    (VpnKind::Tailscale, "Tailscale"),
                    (VpnKind::WireGuard, "WireGuard"),
                ] {
                    let status = self.status(kind);
                    let (verb, available) = match status {
                        Some(s) if s.active => ("uitschakelen", true),
                        Some(_) => ("inschakelen", true),
                        None => ("niet beschikbaar", false),
                    };
                    // The two lines above each toggle are the status card.
                    y += row;
                    self.add(
                        Action::Vpn(kind),
                        rect(gap, y, w - 2 * gap, row),
                        &format!("{label} {verb}"),
                    );
                    if !available || self.busy {
                        self.buttons.last_mut().unwrap().1.fg = w::DIM;
                    }
                    y += row + gap;
                }
                let label = if !self.torch.available() {
                    "Zaklamp niet beschikbaar"
                } else if self.torch.is_on() {
                    "Zaklamp uitschakelen"
                } else {
                    "Zaklamp inschakelen"
                };
                self.add(Action::Torch, rect(gap, y, w - 2 * gap, row), label);
                self.message_y = y + row + gap;
                return;
            }
            Tab::Search => {
                self.field.rect = rect(gap, y, w - 2 * gap, row);
                y += row + gap;
                self.add(Action::Search, rect(gap, y, w / 2 - gap, row), "Zoeken");
                self.add(
                    Action::Keyboard,
                    rect(w / 2 + gap, y, w / 2 - 2 * gap, row),
                    if self.show_keys {
                        "Toetsen verbergen"
                    } else {
                        "Toetsen tonen"
                    },
                );
                y += row + gap;
            }
            Tab::Templates => {
                self.add(
                    Action::Index,
                    rect(gap, y, w - 2 * gap, row),
                    "Index bijwerken",
                );
                y += row + gap;
            }
        }
        if let Some(pkg) = self.selected.as_ref() {
            let verb = if self.installed.as_ref().is_some_and(|s| s.contains(pkg)) {
                "Verwijderen"
            } else {
                "Installeren"
            };
            let label = format!("{verb}: {pkg}");
            self.add(Action::Package, rect(gap, y, w - 2 * gap, row), &label);
            y += row + gap;
        }
        self.message_y = y;
        y += 38;
        let bottom = if self.keyboard().is_some() {
            self.keys.top()
        } else {
            h
        };
        self.list.rect = rect(gap, y, (w - 2 * gap).max(0), (bottom - y).max(0));
        self.list.row_h = (row + 24).max(78);
        let item = |pkg: &str, title: &str, description: &str| {
            let (status, color) = match &self.installed {
                Some(s) if s.contains(pkg) => ("geïnstalleerd", w::GREEN),
                Some(_) => ("beschikbaar", w::FG),
                None => ("status onbekend", w::DIM),
            };
            Item {
                text: format!("{title} [{status}]"),
                sub: description.into(),
                color,
            }
        };
        let items = if self.tab == Tab::Templates {
            TEMPLATES
                .iter()
                .map(|t| item(t.pkg, t.title, t.description))
                .collect()
        } else {
            self.results
                .iter()
                .map(|p| {
                    item(
                        &p.name,
                        &p.name,
                        &format!("{}  {}", p.version, p.description),
                    )
                })
                .collect()
        };
        self.list.set_items(items);
    }

    pub fn draw(&mut self, c: &mut Canvas, mid: &Font, small: &Font) {
        c.fill(0, BAR_H, self.width, self.height - BAR_H, w::BG);
        for (action, button) in &self.buttons {
            button.draw(c, mid);
            if let Action::Vpn(kind) = action {
                let r = button.rect;
                let status = self.status(*kind);
                let (detail, info) = match status {
                    Some(s) => (
                        s.detail.as_str(),
                        format!("{}  {}", s.interface, s.ip.as_deref().unwrap_or("")),
                    ),
                    None => ("Geen VPN gevonden", String::new()),
                };
                c.fill(r.x, r.y - r.h, r.w, r.h, w::PANEL);
                c.text(
                    r.x + 12,
                    r.y - r.h + 2,
                    detail,
                    small,
                    w::FG,
                    w::PANEL,
                    1,
                    Some(r.w - 24),
                );
                c.text(
                    r.x + 12,
                    r.y - r.h / 2,
                    &info,
                    small,
                    w::DIM,
                    w::PANEL,
                    1,
                    Some(r.w - 24),
                );
            }
        }
        if self.tab == Tab::Search {
            self.field.draw(c, mid, small);
        }
        if self.tab != Tab::Extras && self.list.rect.h > 0 {
            self.list.draw(c, mid, small);
        }
        c.text(
            12,
            self.message_y,
            &self.message,
            small,
            w::FG,
            w::BG,
            1,
            Some(self.width - 24),
        );
        if let Some(keys) = self.keyboard() {
            keys.draw(c, mid);
        }
    }

    pub fn keyboard(&mut self) -> Option<&mut Keyboard> {
        (self.tab == Tab::Search && self.show_keys && self.keys.top() >= BAR_H + 200)
            .then_some(&mut self.keys)
    }

    fn activate(&mut self, action: Action) {
        match action {
            Action::Tab(tab) if tab != self.tab => {
                self.tab = tab;
                self.selected = None;
                self.list.offset = 0;
                if !self.busy {
                    self.message.clear();
                }
                if tab == Tab::Extras {
                    self.refresh();
                }
            }
            Action::Keyboard => {
                self.selected = None;
                self.show_keys = !self.show_keys;
                self.keys.active = None;
                self.keys.repeat_at = None;
            }
            Action::Search if !self.busy => {
                self.selected = None;
                self.results.clear();
                self.list.offset = 0;
                let query = self.field.value.trim();
                if validate_pkg_name(query) {
                    self.start(Job::Search(query.into()), "Pakketten zoeken…");
                    return;
                }
                self.message = "Voer een geldige pakketnaam in".into();
            }
            Action::Index => {
                self.start(Job::Index, "Pakketindex bijwerken…");
                return;
            }
            Action::Package if !self.busy => {
                if let (Some(name), Some(installed)) = (self.selected.take(), &self.installed) {
                    let remove = installed.contains(&name);
                    self.start(Job::Package { name, remove }, "Pakket wijzigen…");
                    return;
                }
            }
            Action::Vpn(kind) if !self.busy => {
                if let Some(s) = self.status(kind) {
                    self.start(Job::Vpn(s.clone()), "VPN wijzigen…");
                    return;
                }
            }
            Action::Torch if self.torch.available() => {
                self.message = match self.torch.set_on(!self.torch.is_on()) {
                    Ok(()) => String::new(),
                    Err(_) => "Zaklamp schakelen mislukt".into(),
                };
            }
            _ => {}
        }
        self.layout();
    }

    pub fn touch(&mut self, ev: Gesture, now: f64) -> bool {
        if matches!(ev, Gesture::Down(_, _)) {
            self.cancel_input();
        }
        let instant = crate::app::instant(now);
        if let Some(keys) = self.keyboard() {
            let (handled, key) = keys.touch(ev, instant);
            if let Some(key) = key {
                self.key(key);
            }
            if handled {
                return true;
            }
        }
        self.touch_controls(ev)
    }

    pub(crate) fn touch_controls(&mut self, ev: Gesture) -> bool {
        for (action, button) in &mut self.buttons {
            let (handled, clicked) = button.touch(ev);
            if clicked {
                let action = *action;
                self.activate(action);
                return true;
            }
            if handled {
                return true;
            }
        }
        if self.tab == Tab::Search
            && matches!(ev, Gesture::Down(x,y) if self.field.rect.contains(x,y))
        {
            self.show_keys = true;
            self.selected = None;
            self.layout();
            return true;
        }
        if self.tab == Tab::Extras {
            return false;
        }
        let (handled, tapped) = self.list.touch(ev);
        if let Some(i) = tapped {
            if self.busy || self.installed.is_none() {
                return true;
            }
            self.selected = if self.tab == Tab::Templates {
                TEMPLATES.get(i).map(|t| t.pkg.into())
            } else {
                self.results.get(i).map(|p| p.name.clone())
            };
            if self.tab == Tab::Search {
                self.show_keys = false;
            }
            self.layout();
        }
        handled
    }

    pub fn key(&mut self, k: Key) {
        if self.tab != Tab::Search || self.busy {
            return;
        }
        match k.name {
            KeyName::Named("enter") => self.activate(Action::Search),
            KeyName::Named("escape") | KeyName::Named("esc") => {
                self.show_keys = false;
                self.selected = None;
                self.layout();
            }
            _ if self.field.key(k) => {
                self.selected = None;
                self.results.clear();
                self.message.clear();
                self.layout();
            }
            _ => {}
        }
    }

    pub fn tick(&mut self, now: f64) -> bool {
        let changed = self.poll();
        let instant = crate::app::instant(now);
        if let Some(key) = self.keyboard().and_then(|k| k.tick(instant)) {
            self.key(key);
            return true;
        }
        changed
    }

    pub fn cancel_input(&mut self) {
        for (_, button) in &mut self.buttons {
            button.pressed = false;
        }
        self.list.start = None;
        self.list.pressed = None;
        self.keys.cancel();
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use std::sync::{Arc, Mutex};
    use std::time::{SystemTime, UNIX_EPOCH};

    #[test]
    fn deadlines_match_package_and_network_operations() {
        for (program, op, seconds) in [
            ("apk", "info", 10),
            ("apk", "search", 10),
            ("wg", "show", 10),
            ("tailscale", "status", 10),
            ("wg-quick", "up", 30),
            ("tailscale", "down", 30),
            ("rc-service", "tailscale", 30),
            ("apk", "update", 120),
            ("apk", "del", 120),
            ("apk", "add", 120),
        ] {
            assert_eq!(
                operation_timeout(program, &[op]),
                Duration::from_secs(seconds)
            );
        }
    }

    #[test]
    fn package_names_and_arguments() {
        for valid in ["a", "A_b.c++-2", &"a".repeat(80)] {
            assert!(validate_pkg_name(valid));
        }
        for invalid in [
            "",
            "-f",
            "--help",
            "a b",
            "x\ny",
            "x;y",
            "$(id)",
            "a|b",
            "a/b",
            "*",
            "a=b",
            "é",
            &"a".repeat(81),
        ] {
            assert!(!validate_pkg_name(invalid));
            for result in [LinuxApkApi.install(invalid), LinuxApkApi.remove(invalid)] {
                assert_eq!(result.unwrap_err().kind(), io::ErrorKind::InvalidInput);
            }
            assert_eq!(
                LinuxApkApi.search(invalid).unwrap_err().kind(),
                io::ErrorKind::InvalidInput
            );
        }
        assert_eq!(TEMPLATES.len(), 11);
        let pkgs: BTreeSet<_> = TEMPLATES.iter().map(|t| t.pkg).collect();
        assert_eq!(pkgs.len(), TEMPLATES.len());
        assert!(pkgs.into_iter().all(validate_pkg_name));
    }

    #[test]
    fn parse_installed_and_verbose_search() {
        assert_eq!(
            parse_apk_info("nano\r\ncurl\nnano\n\nwarning: bad input\n-f\n"),
            BTreeSet::from(["curl".into(), "nano".into()])
        );
        let data = "not a package\nwireguard-tools-1.0.20260223-r0 - Secure VPN - userspace\nlib-2-3.0_rc1-r12 - A library\ncurl-8.1\n-bad-1-r0 - Oops";
        let found = parse_apk_search(data);
        assert_eq!(found.len(), 3);
        assert_eq!(
            found[0],
            ApkPackage {
                name: "wireguard-tools".into(),
                version: "1.0.20260223-r0".into(),
                description: "Secure VPN - userspace".into()
            }
        );
        assert_eq!(found[1].name, "lib-2");
        assert_eq!(found[1].version, "3.0_rc1-r12");
        assert_eq!(found[2].description, "");
        let many: String = (0..110).map(|n| format!("pkg{n}-1-r0 - test\n")).collect();
        assert_eq!(parse_apk_search(&many).len(), 100);
        assert_eq!(parse_apk_search(&many)[99].name, "pkg99");
    }

    #[test]
    fn sysfs_torch_selects_valid_led_reads_back_and_handles_removal() {
        let nonce = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let root = std::env::temp_dir().join(format!("i14-led-{}-{nonce}", std::process::id()));
        fs::create_dir(&root).unwrap();
        for (name, max) in [("lcd-backlight", "100"), ("camera:torch-invalid", "bad")] {
            let d = root.join(name);
            fs::create_dir(&d).unwrap();
            fs::write(d.join("max_brightness"), max).unwrap();
            fs::write(d.join("brightness"), "1").unwrap();
        }
        let mut absent = SysfsTorchApi::discover(&root);
        assert!(!absent.available() && !absent.is_on());
        assert_eq!(
            absent.set_on(true).unwrap_err().kind(),
            io::ErrorKind::NotFound
        );
        let led = root.join("camera:flash");
        fs::create_dir(&led).unwrap();
        fs::write(led.join("max_brightness"), "255\n").unwrap();
        let level = led.join("brightness");
        fs::write(&level, "0\n").unwrap();
        let mut torch = SysfsTorchApi::discover(&root);
        assert!(torch.available() && !torch.is_on());
        torch.set_on(true).unwrap();
        assert_eq!(fs::read_to_string(&level).unwrap(), "255\n");
        assert!(torch.is_on());
        torch.set_on(false).unwrap();
        assert_eq!(fs::read_to_string(&level).unwrap(), "0\n");
        fs::remove_file(level).unwrap();
        assert!(!torch.available());
        assert!(torch.set_on(true).is_err());
        assert_eq!(
            fs::read_to_string(root.join("lcd-backlight/brightness")).unwrap(),
            "1"
        );
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn vpn_status_and_interface_names() {
        let active =
            tailscale_status(r#"{"BackendState":"Running","TailscaleIPs":["100.64.1.2"]}"#)
                .unwrap();
        assert!(active.active);
        assert_eq!(active.ip.as_deref(), Some("100.64.1.2"));
        let login =
            tailscale_status(r#"{"BackendState":"NeedsLogin","TailscaleIPs":null}"#).unwrap();
        assert!(!login.active && login.ip.is_none());
        assert_eq!(login.detail, "Aanmelden vereist");
        assert!(tailscale_status("bad").is_none());
        assert!(valid_interface("wg-nl_1"));
        for bad in ["../wg0", "-n", ".", "..", "two ifaces", "1234567890123456"] {
            assert!(!valid_interface(bad));
        }
    }

    #[derive(Default)]
    struct FakeApk(Mutex<BTreeSet<String>>);
    impl ApkApi for FakeApk {
        fn installed_packages(&self) -> io::Result<BTreeSet<String>> {
            Ok(self.0.lock().unwrap().clone())
        }
        fn search(&self, q: &str) -> io::Result<Vec<ApkPackage>> {
            assert_eq!(q, "nano");
            Ok(parse_apk_search("nano-1-r0 - Teksteditor"))
        }
        fn install(&self, pkg: &str) -> io::Result<String> {
            assert!(self.0.lock().unwrap().insert(pkg.into()));
            Ok(String::new())
        }
        fn remove(&self, pkg: &str) -> io::Result<String> {
            assert!(self.0.lock().unwrap().remove(pkg));
            Ok(String::new())
        }
        fn update_index(&self) -> io::Result<String> {
            Ok(String::new())
        }
    }

    #[derive(Default)]
    struct FakeVpn(Mutex<[bool; 2]>);
    impl VpnApi for FakeVpn {
        fn status(&self) -> VpnStatus {
            self.statuses().remove(0)
        }
        fn statuses(&self) -> Vec<VpnStatus> {
            let active = self.0.lock().unwrap();
            [VpnKind::Tailscale, VpnKind::WireGuard]
                .into_iter()
                .enumerate()
                .map(|(i, kind)| VpnStatus {
                    kind,
                    active: active[i],
                    ..VpnStatus::default()
                })
                .collect()
        }
        fn set_active(&self, kind: VpnKind, on: bool) -> io::Result<String> {
            self.0.lock().unwrap()[usize::from(kind == VpnKind::WireGuard)] = on;
            Ok(String::new())
        }
    }
    struct FakeTorch(Arc<Mutex<bool>>);
    impl TorchApi for FakeTorch {
        fn available(&self) -> bool {
            true
        }
        fn is_on(&self) -> bool {
            *self.0.lock().unwrap()
        }
        fn set_on(&mut self, on: bool) -> io::Result<()> {
            *self.0.lock().unwrap() = on;
            Ok(())
        }
    }

    pub(crate) fn offline_page(w: i32, h: i32) -> AppsPage {
        AppsPage::new(
            w,
            h,
            Box::<FakeApk>::default(),
            Box::<FakeVpn>::default(),
            Box::new(SysfsTorchApi { led: None }),
        )
    }

    fn settle(page: &mut AppsPage) {
        let until = Instant::now() + Duration::from_secs(5);
        while page.busy {
            assert!(Instant::now() < until, "werker reageert niet");
            page.tick(2.0);
            std::thread::yield_now();
        }
    }

    fn tap(page: &mut AppsPage, r: Rect) {
        let (x, y) = (r.x + r.w / 2, r.y + r.h / 2);
        assert!(page.touch(Gesture::Down(x, y), 1.0));
        assert!(page.touch(Gesture::Up(x, y), 1.1));
    }
    fn click(page: &mut AppsPage, action: Action) {
        let area = page
            .buttons
            .iter()
            .find(|(a, _)| *a == action)
            .unwrap()
            .1
            .rect;
        tap(page, area);
    }
    fn first_row(page: &mut AppsPage) {
        let r = page.list.rect;
        tap(page, rect(r.x, r.y, r.w, page.list.row_h));
    }

    #[test]
    fn interrupted_gestures_and_missing_hardware() {
        let mut page = AppsPage::new(
            720,
            1600,
            Box::new(FakeApk::default()),
            Box::new(FakeVpn::default()),
            Box::new(SysfsTorchApi { led: None }),
        );
        settle(&mut page);
        first_row(&mut page);
        let button = page
            .buttons
            .iter()
            .find(|(a, _)| *a == Action::Package)
            .unwrap()
            .1
            .rect;
        let (x, y) = (button.x + 10, button.y + 10);
        assert!(page.touch(Gesture::Down(x, y), 1.0));
        page.cancel_input();
        assert!(!page.touch(Gesture::Up(x, y), 1.1));
        assert!(page.installed.as_ref().unwrap().is_empty());
        click(&mut page, Action::Tab(Tab::Extras));
        settle(&mut page);
        let (_, torch) = page
            .buttons
            .iter()
            .find(|(a, _)| *a == Action::Torch)
            .unwrap();
        assert_eq!(torch.label, "Zaklamp niet beschikbaar");
        click(&mut page, Action::Torch);
        assert!(!page.busy);
        let invalid = VpnStatus {
            kind: VpnKind::WireGuard,
            interface: "../wg0".into(),
            ..VpnStatus::default()
        };
        assert_eq!(
            LinuxVpnApi.toggle(&invalid).unwrap_err().kind(),
            io::ErrorKind::InvalidInput
        );
    }

    #[test]
    fn ui_templates_search_vpns_and_torch() {
        let torch = Arc::new(Mutex::new(false));
        let mut page = AppsPage::new(
            720,
            1600,
            Box::new(FakeApk::default()),
            Box::new(FakeVpn::default()),
            Box::new(FakeTorch(torch.clone())),
        );
        settle(&mut page);
        let mut psf = vec![0x36, 0x04, 0, 16];
        psf.resize(4 + 256 * 16, 0xaa);
        let font = Font::parse_any(&psf, 256).unwrap();
        let mut canvas = Canvas::new(720, 1600, None);
        click(&mut page, Action::Index);
        settle(&mut page);
        assert_eq!(page.message, "Pakketindex bijgewerkt");
        first_row(&mut page);
        assert_eq!(page.selected.as_deref(), Some("caddy"));
        assert!(page.installed.as_ref().unwrap().is_empty());
        click(&mut page, Action::Package);
        settle(&mut page);
        assert_eq!(page.list.items[0].color, w::GREEN);
        page.draw(&mut canvas, &font, &font);
        assert!(canvas
            .buf
            .as_chunks::<4>()
            .0
            .iter()
            .any(|p| p[..3] == w::GREEN));
        first_row(&mut page);
        click(&mut page, Action::Package);
        settle(&mut page);
        assert!(page.installed.as_ref().unwrap().is_empty());

        click(&mut page, Action::Tab(Tab::Search));
        assert!(page.keyboard().is_some());
        page.key(Key::plain(KeyName::Char('-')));
        click(&mut page, Action::Search);
        assert!(!page.busy);
        assert_eq!(page.message, "Voer een geldige pakketnaam in");
        page.key(Key::plain(KeyName::Named("backspace")));
        for ch in ["n", "a", "n", "o"] {
            let r = page
                .keyboard()
                .unwrap()
                .keys
                .iter()
                .find(|k| k.out == ch)
                .unwrap()
                .hit;
            tap(&mut page, r);
        }
        page.draw(&mut canvas, &font, &font);
        page.key(Key::plain(KeyName::Named("enter")));
        settle(&mut page);
        assert!(page.keyboard().is_none());
        assert_eq!(page.results[0].name, "nano");
        click(&mut page, Action::Keyboard);
        assert!(page.keyboard().is_some());
        click(&mut page, Action::Keyboard);
        for remove in [false, true] {
            first_row(&mut page);
            let installed = page.installed.as_ref().unwrap().contains("nano");
            assert_eq!(installed, remove);
            click(&mut page, Action::Package);
            settle(&mut page);
            assert_eq!(page.installed.as_ref().unwrap().contains("nano"), !remove);
        }

        click(&mut page, Action::Tab(Tab::Extras));
        settle(&mut page);
        for kind in [VpnKind::Tailscale, VpnKind::WireGuard, VpnKind::Tailscale] {
            let old = page.status(kind).unwrap().active;
            click(&mut page, Action::Vpn(kind));
            settle(&mut page);
            assert_ne!(page.status(kind).unwrap().active, old);
        }
        assert!(page.status(VpnKind::WireGuard).unwrap().active);
        for value in [true, false] {
            click(&mut page, Action::Torch);
            assert_eq!(*torch.lock().unwrap(), value);
        }
        page.draw(&mut canvas, &font, &font);
        assert_eq!(canvas.pixel(8, BAR_H + 8), w::PANEL);
        assert_eq!(canvas.pixel(0, 0), [0, 0, 0]);
        page.resize(1600, 720);
        click(&mut page, Action::Tab(Tab::Search));
        page.draw(&mut Canvas::new(1600, 720, None), &font, &font);
        assert!(page.list.rect.w > 720);
    }
}
