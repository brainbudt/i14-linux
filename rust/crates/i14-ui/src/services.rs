//! OpenRC controls, local DNS health, device telemetry and recent system logs.

use std::fs;
use std::io::{self, Read, Seek, SeekFrom};
use std::os::fd::AsRawFd;
use std::os::unix::process::CommandExt;
use std::path::Path;
use std::process::{Command, Output, Stdio};
use std::sync::mpsc::{self, Receiver, Sender};
use std::time::{Duration, Instant};

use i14_config::charge_status::{self, read_text as read};

use crate::app::BAR_H;
use crate::canvas::{Canvas, Rgb};
use crate::font::Font;
use crate::input::Gesture;
use crate::widgets::{self as w, rect, Button, Item, ListView};

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ServiceState {
    Started,
    Stopped,
    Crashed,
    Other(String),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ServiceEntry {
    pub name: String,
    pub state: ServiceState,
    pub runlevel: String,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ServiceAction {
    Start,
    Stop,
    Restart,
}

impl ServiceAction {
    fn argument(self) -> &'static str {
        match self {
            Self::Start => "start",
            Self::Stop => "stop",
            Self::Restart => "restart",
        }
    }
}

#[derive(Debug, Default)]
pub struct DnsStatus {
    pub unbound_running: bool,
    pub health_ok: bool,
    pub health_detail: String,
    pub client_cidrs_count: Option<usize>,
}

#[derive(Debug, Default)]
pub struct SysTelemetry {
    pub cpu_load_1m: String,
    pub cpu_load_5m: String,
    pub cpu_freq_mhz: Option<u32>,
    pub mem_used_mb: u64,
    pub mem_total_mb: u64,
    pub batt_temp_c: Option<f32>,
    pub soc_temp_c: Option<f32>,
    pub gauge_mode: Option<String>,
    pub anchored: Option<bool>,
    pub q_rem_mah: Option<f64>,
    pub q_full_mah: Option<f64>,
}

pub fn validate_service_name(name: &str) -> bool {
    (1..=64).contains(&name.len())
        && !name.starts_with('-')
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b))
}

pub fn parse_rc_status(output: &str) -> Vec<ServiceEntry> {
    let mut entries = Vec::new();
    let mut runlevel = "";
    for line in output.lines().map(str::trim) {
        let header = line
            .strip_prefix("Dynamic ")
            .or_else(|| line.strip_prefix("Stacked "))
            .unwrap_or(line);
        if let Some(level) = header.strip_prefix("Runlevel:") {
            runlevel = level.trim();
            continue;
        }
        let Some((name, value)) = line.strip_suffix(']').and_then(|s| s.split_once('[')) else {
            continue;
        };
        let name = name.trim();
        let value = value.trim();
        if !validate_service_name(name) || value.is_empty() {
            continue;
        }
        let state = match value.split_whitespace().next() {
            Some("started") => ServiceState::Started,
            Some("stopped") => ServiceState::Stopped,
            Some("crashed") => ServiceState::Crashed,
            _ => ServiceState::Other(value.into()),
        };
        entries.push(ServiceEntry {
            name: name.into(),
            state,
            runlevel: runlevel.into(),
        });
    }
    entries
}

/// Returns (used, total) in MiB, the units of the UI memory meter.
pub fn parse_meminfo(text: &str) -> Option<(u64, u64)> {
    let kb = |key: &str| {
        let mut fields = text
            .lines()
            .find_map(|s| s.strip_prefix(key))?
            .split_whitespace();
        let n = fields.next()?.parse::<u64>().ok()?;
        (fields.next() == Some("kB")).then_some(n)
    };
    let total = kb("MemTotal:")?;
    let available = kb("MemAvailable:").or_else(|| {
        kb("MemFree:")?
            .checked_add(kb("Buffers:")?)?
            .checked_add(kb("Cached:")?)
    })?;
    Some((total.checked_sub(available)? / 1024, total / 1024))
}

pub fn parse_loadavg(text: &str) -> (String, String) {
    let mut fields = text.split_whitespace();
    let mut load = || {
        fields
            .next()
            .filter(|s| s.parse::<f64>().is_ok_and(|n| n.is_finite() && n >= 0.0))
            .unwrap_or("?")
            .into()
    };
    (load(), load())
}

pub fn parse_dns_clients_count(text: &str) -> usize {
    text.lines()
        .filter_map(|line| line.split('#').next().map(str::trim))
        .filter(|cidr| client_network(cidr))
        .collect::<std::collections::BTreeSet<_>>()
        .len()
}

pub fn parse_batt_temp_decideg(text: &str) -> Option<f32> {
    Some(text.trim().parse::<i32>().ok()? as f32 / 10.0)
}

pub fn parse_thermal_millideg(text: &str) -> Option<f32> {
    Some(text.trim().parse::<i32>().ok()? as f32 / 1000.0)
}

/// For inputs of unknown origin. Live sysfs readings always use their specific unit.
pub fn parse_temp_millideg(text: &str) -> Option<f32> {
    if text.trim().parse::<i32>().ok()?.unsigned_abs() >= 1000 {
        parse_thermal_millideg(text)
    } else {
        parse_batt_temp_decideg(text)
    }
}

pub trait SystemApi: Send {
    fn list_services(&self) -> io::Result<Vec<ServiceEntry>>;
    fn control_service(&self, name: &str, action: ServiceAction) -> io::Result<String>;
    fn dns_status(&self) -> DnsStatus;
    fn telemetry(&self) -> SysTelemetry;
    fn recent_logs(&self, max_lines: usize) -> Vec<String>;
}

#[derive(Default)]
pub struct LinuxSystemApi;

pub(crate) const CAPTURE_LIMIT: usize = 256 * 1024;

/// Wait for both EOFs and the child under one deadline. Keep the group leader
/// unreaped until EOF so its process group ID cannot be recycled during cleanup.
pub(crate) fn bounded_output(
    cmd: &mut Command,
    timeout: Duration,
    limit: usize,
) -> io::Result<Output> {
    let deadline = Instant::now() + timeout;
    let mut child = cmd
        .process_group(0)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;
    let mut stdout = child.stdout.take().unwrap();
    let mut stderr = child.stderr.take().unwrap();
    let mut fds = [stdout.as_raw_fd(), stderr.as_raw_fd()].map(|fd| libc::pollfd {
        fd,
        events: libc::POLLIN,
        revents: 0,
    });
    let mut streams: [&mut dyn Read; 2] = [&mut stdout, &mut stderr];
    let mut bytes = [Vec::new(), Vec::new()];
    let mut oversized = false;
    let mut buf = [0u8; 8192];
    let status = (|| loop {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Err(io::Error::new(
                io::ErrorKind::TimedOut,
                "De opdracht duurde te lang.",
            ));
        }
        if fds.iter().all(|p| p.fd < 0) {
            if let Some(status) = child.try_wait()? {
                return Ok(status);
            }
            std::thread::sleep(remaining.min(Duration::from_millis(10)));
            continue;
        }
        // Each pipe has one reader. One read after poll cannot wait for more bytes.
        let ready = unsafe {
            libc::poll(
                fds.as_mut_ptr(),
                2,
                remaining.as_millis().min(i32::MAX as u128) as i32,
            )
        };
        if ready < 0 {
            let e = io::Error::last_os_error();
            if e.kind() == io::ErrorKind::Interrupted {
                continue;
            }
            return Err(e);
        }
        for (i, p) in fds.iter_mut().enumerate() {
            if p.revents == 0 {
                continue;
            }
            match streams[i].read(&mut buf) {
                Ok(0) => p.fd = -1,
                Ok(n) => {
                    let keep = n.min(limit - bytes[i].len());
                    bytes[i].extend_from_slice(&buf[..keep]);
                    oversized |= keep < n;
                }
                Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
                Err(e) => return Err(e),
            }
        }
    })();
    let status = status.inspect_err(|_| {
        // process_group(0) created this child's private group before exec.
        unsafe {
            libc::kill(-(child.id() as i32), libc::SIGKILL);
        }
        let _ = child.kill();
        let _ = child.wait();
    })?;
    if oversized {
        return Err(io::Error::other("De uitvoer is te groot om te tonen."));
    }
    let [stdout, stderr] = bytes;
    Ok(Output {
        status,
        stdout,
        stderr,
    })
}

fn checked_output(cmd: &mut Command, seconds: u64) -> io::Result<String> {
    let out = bounded_output(cmd, Duration::from_secs(seconds), CAPTURE_LIMIT)?;
    if !out.status.success() {
        return Err(io::Error::other(format!(
            "Opdracht mislukt ({})",
            out.status
        )));
    }
    Ok(String::from_utf8_lossy(&out.stdout).into_owned())
}

const DNS_TEST_NAME: &str = "i14-health.invalid.";
const DNS_TEST_IP: &str = "192.0.2.1";

fn health_answer(program: &str, text: &str) -> bool {
    if program == "nslookup" {
        let mut expected_name = false;
        for line in text.lines().map(str::trim) {
            if let Some(name) = line.strip_prefix("Name:") {
                expected_name =
                    name.trim().trim_end_matches('.') == DNS_TEST_NAME.trim_end_matches('.');
            } else if expected_name
                && line.starts_with("Address")
                && line
                    .split_once(':')
                    .and_then(|(_, tail)| tail.split_whitespace().next())
                    == Some(DNS_TEST_IP)
            {
                return true;
            }
        }
        return false;
    }
    // dig is restricted to answers; drill also prints authority/additional sections.
    let mut answers = program == "dig";
    for line in text.lines().map(str::trim) {
        if line.starts_with(";;") {
            answers = line == ";; ANSWER SECTION:";
        } else if answers {
            let mut fields = line.split_whitespace();
            if fields.next() == Some(DNS_TEST_NAME) && fields.skip(1).eq(["IN", "A", DNS_TEST_IP]) {
                return true;
            }
        }
    }
    false
}

fn dns_health() -> (bool, &'static str) {
    let queries: [(&str, &[&str]); 3] = [
        ("nslookup", &[DNS_TEST_NAME, "127.0.0.1"]),
        (
            "dig",
            &[
                "+noall",
                "+answer",
                "+tries=1",
                "+time=2",
                "@127.0.0.1",
                DNS_TEST_NAME,
                "A",
            ],
        ),
        ("drill", &["@127.0.0.1", DNS_TEST_NAME, "A"]),
    ];
    for (program, args) in queries {
        match checked_output(Command::new(program).args(args), 10) {
            Ok(text) if health_answer(program, &text) => return (true, "Testrecord gevonden"),
            Err(e) if e.kind() == io::ErrorKind::NotFound => continue,
            _ => return (false, "Geen geldig antwoord"),
        }
    }
    (false, "DNS-test niet beschikbaar")
}

fn policy_text(path: &Path) -> io::Result<String> {
    let mut text = String::new();
    crate::files::open_regular(path)?
        .take(CAPTURE_LIMIT as u64 + 1)
        .read_to_string(&mut text)?;
    if text.len() > CAPTURE_LIMIT {
        return Err(io::Error::other("DNS-beleid te groot"));
    }
    Ok(text)
}

fn client_network(value: &str) -> bool {
    let address = value.split('/').next().unwrap_or(value);
    address
        .parse::<std::net::IpAddr>()
        .is_ok_and(|ip| !ip.is_loopback())
}

fn collect_acl<'a>(
    text: &'a str,
    networks: &mut std::collections::BTreeSet<String>,
) -> Vec<&'a str> {
    let mut includes = Vec::new();
    for line in text.lines() {
        let line = line.split('#').next().unwrap_or("").trim();
        let mut fields = line.split_whitespace();
        if fields.next() == Some("access-control:") {
            if let (Some(cidr), Some("allow")) = (fields.next(), fields.next()) {
                if client_network(cidr) {
                    networks.insert(cidr.to_owned());
                }
            }
        } else if let Some(path) = line
            .strip_prefix("include:")
            .or_else(|| line.strip_prefix("include-toplevel:"))
        {
            includes.push(path.trim().trim_matches('"'));
        }
    }
    includes
}

fn configured_clients(etc: &Path) -> Option<usize> {
    let dir = etc.join("unbound");
    let mut networks = std::collections::BTreeSet::new();
    let mut files = std::collections::BTreeSet::new();
    let mut scan_dropins = false;
    let main_found = match policy_text(&dir.join("unbound.conf")) {
        Ok(text) => {
            for include in collect_acl(&text, &mut networks) {
                let path = Path::new(include);
                let relative = path.strip_prefix("/etc/unbound").unwrap_or(path);
                let name = relative.strip_prefix("unbound.conf.d").ok()?;
                if name == Path::new("*.conf") {
                    scan_dropins = true;
                } else if name.components().count() == 1
                    && name.extension().is_some_and(|ext| ext == "conf")
                {
                    files.insert(dir.join(relative));
                } else {
                    return None;
                }
            }
            true
        }
        Err(e) if e.kind() == io::ErrorKind::NotFound => false,
        Err(_) => return None,
    };
    if !main_found || scan_dropins {
        match fs::read_dir(dir.join("unbound.conf.d")) {
            Ok(entries) => {
                for entry in entries {
                    let path = entry.ok()?.path();
                    if path.extension().is_some_and(|ext| ext == "conf") {
                        files.insert(path);
                    }
                }
            }
            Err(e) if !main_found && e.kind() == io::ErrorKind::NotFound => {}
            Err(_) => return None,
        }
    }
    if main_found || !files.is_empty() {
        for path in files {
            let text = policy_text(&path).ok()?;
            // Nested or unsupported includes make the configured count unknown.
            if !collect_acl(&text, &mut networks).is_empty() {
                return None;
            }
        }
        return Some(networks.len());
    }
    for path in [
        etc.join("i14/dns-clients.conf"),
        dir.join("dns-clients.conf"),
    ] {
        match policy_text(&path) {
            Ok(text) => return Some(parse_dns_clients_count(&text)),
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            Err(_) => return None,
        }
    }
    None
}

fn log_tail(path: &Path) -> io::Result<String> {
    let mut file = crate::files::open_regular(path)?;
    let start = file.metadata()?.len().saturating_sub(CAPTURE_LIMIT as u64);
    file.seek(SeekFrom::Start(start))?;
    let mut bytes = Vec::new();
    file.take(CAPTURE_LIMIT as u64).read_to_end(&mut bytes)?;
    Ok(String::from_utf8_lossy(&bytes).into_owned())
}

impl SystemApi for LinuxSystemApi {
    fn list_services(&self) -> io::Result<Vec<ServiceEntry>> {
        Ok(parse_rc_status(&checked_output(
            Command::new("rc-status").arg("-a").env("RC_NOCOLOR", "YES"),
            10,
        )?))
    }

    fn control_service(&self, name: &str, action: ServiceAction) -> io::Result<String> {
        if !validate_service_name(name) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "Ongeldige servicenaam",
            ));
        }
        checked_output(
            Command::new("rc-service").args([name, action.argument()]),
            30,
        )?;
        let result = match action {
            ServiceAction::Start => "gestart",
            ServiceAction::Stop => "gestopt",
            ServiceAction::Restart => "herstart",
        };
        Ok(format!("{name} {result}"))
    }

    fn dns_status(&self) -> DnsStatus {
        let unbound_running = self.list_services().is_ok_and(|entries| {
            entries
                .iter()
                .any(|e| e.name == "unbound" && e.state == ServiceState::Started)
        });
        let (health_ok, detail) = dns_health();
        DnsStatus {
            unbound_running,
            health_ok,
            health_detail: detail.into(),
            client_cidrs_count: configured_clients(Path::new("/etc")),
        }
    }

    fn telemetry(&self) -> SysTelemetry {
        let (cpu_load_1m, cpu_load_5m) = parse_loadavg(&read("/proc/loadavg"));
        let (mem_used_mb, mem_total_mb) = parse_meminfo(&read("/proc/meminfo")).unwrap_or_default();
        let charge = charge_status::read_status(
            charge_status::STATUS,
            charge_status::BOOT_ID,
            i14_sys::monotonic(),
            Some(charge_status::MAX_AGE),
        );
        let field = |key: &str| charge.as_ref()?.raw.get(key);
        SysTelemetry {
            cpu_load_1m,
            cpu_load_5m,
            mem_used_mb,
            mem_total_mb,
            cpu_freq_mhz: read("/sys/devices/system/cpu/cpu0/cpufreq/scaling_cur_freq")
                .parse::<u32>()
                .ok()
                .map(|n| n / 1000),
            batt_temp_c: parse_batt_temp_decideg(&read("/sys/class/power_supply/battery/temp")),
            soc_temp_c: parse_thermal_millideg(&read("/sys/class/thermal/thermal_zone0/temp")),
            gauge_mode: field("gauge_mode")
                .and_then(|v| v.as_str())
                .map(String::from),
            anchored: field("anchored").and_then(|v| v.as_bool()),
            q_rem_mah: field("q_rem_mah").and_then(|v| v.as_f64()),
            q_full_mah: field("q_full_mah").and_then(|v| v.as_f64()),
        }
    }

    fn recent_logs(&self, max_lines: usize) -> Vec<String> {
        if max_lines == 0 {
            return Vec::new();
        }
        let text = checked_output(&mut Command::new("dmesg"), 10)
            .ok()
            .filter(|s| !s.trim().is_empty())
            .or_else(|| log_tail(Path::new("/var/log/messages")).ok());
        let Some(text) = text else {
            return vec!["Logboek niet beschikbaar".into()];
        };
        let mut lines: Vec<_> = text
            .lines()
            .rev()
            .take(max_lines)
            .map(|s| s.chars().take(512).collect())
            .collect();
        lines.reverse();
        lines
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Tab {
    Services,
    System,
    Logs,
}

enum Request {
    Read(Tab),
    Control(String, ServiceAction),
}

enum Snapshot {
    Services(io::Result<Vec<ServiceEntry>>, Option<String>),
    System(DnsStatus, SysTelemetry),
    Logs(Vec<String>),
}

impl Request {
    fn run(self, api: &dyn SystemApi) -> Snapshot {
        match self {
            Self::Read(Tab::Services) => Snapshot::Services(api.list_services(), None),
            Self::Read(Tab::System) => Snapshot::System(api.dns_status(), api.telemetry()),
            Self::Read(Tab::Logs) => Snapshot::Logs(api.recent_logs(200)),
            Self::Control(name, action) => {
                let message = api
                    .control_service(&name, action)
                    .unwrap_or_else(|_| format!("Actie voor {name} mislukt"));
                Snapshot::Services(api.list_services(), Some(message))
            }
        }
    }
}

fn item(title: impl Into<String>, detail: impl Into<String>, color: Rgb) -> Item {
    Item {
        text: title.into(),
        sub: detail.into(),
        color,
    }
}

fn service_item(entry: ServiceEntry) -> Item {
    let (state, color) = match entry.state {
        ServiceState::Started => ("Actief", w::GREEN),
        ServiceState::Stopped => ("Gestopt", w::DIM),
        ServiceState::Crashed => ("Gecrasht", w::RED),
        ServiceState::Other(s) => (
            match s.as_str() {
                "starting" => "Wordt gestart",
                "stopping" => "Wordt gestopt",
                "inactive" => "Inactief",
                "scheduled" => "Ingepland",
                "failed" => "Mislukt",
                "unsupervised" => "Zonder toezicht",
                _ => "Onbekende status",
            },
            w::YELLOW,
        ),
    };
    item(entry.name, format!("{state} · {}", entry.runlevel), color)
}

fn system_items(dns: DnsStatus, sys: &SysTelemetry) -> Vec<Item> {
    let good = dns.unbound_running && dns.health_ok;
    let dns_label = if good {
        "Unbound DNS · in orde"
    } else if dns.unbound_running {
        "Unbound DNS · controle mislukt"
    } else {
        "Unbound DNS · niet actief"
    };
    let ram = if sys.mem_total_mb == 0 {
        "Onbekend".into()
    } else {
        format!("{} van {} MB in gebruik", sys.mem_used_mb, sys.mem_total_mb)
    };
    let temp =
        |v: Option<f32>| v.map_or_else(|| "?".into(), |c| format!("{c:.1} °C").replace('.', ","));
    let capacity = |v: Option<f64>| v.map_or_else(|| "?".into(), |n| format!("{n:.0}"));
    let mode = match sys.gauge_mode.as_deref() {
        Some("hw_car") => "HW-CAR",
        Some(mode) => mode,
        None => "onbekend",
    };
    let anchor = match sys.anchored {
        Some(true) => "Verankerd",
        Some(false) => "Niet verankerd",
        None => "Onbekend",
    };
    vec![
        item(
            dns_label,
            dns.health_detail,
            if good { w::GREEN } else { w::RED },
        ),
        item(
            "Toegestane clientnetwerken (ingesteld beleid)",
            dns.client_cidrs_count
                .map_or_else(|| "onbekend".into(), |n| n.to_string()),
            w::FG,
        ),
        item(
            "Systeembelasting",
            format!("1 min: {}   5 min: {}", sys.cpu_load_1m, sys.cpu_load_5m),
            w::FG,
        ),
        item(
            "CPU-frequentie",
            sys.cpu_freq_mhz
                .map_or_else(|| "Onbekend".into(), |n| format!("{n} MHz")),
            w::FG,
        ),
        item("Werkgeheugen", ram, w::FG),
        item(
            "Temperatuur",
            format!(
                "Accu: {}   SoC: {}",
                temp(sys.batt_temp_c),
                temp(sys.soc_temp_c)
            ),
            w::FG,
        ),
        item(
            format!("Acculading ({mode})"),
            format!(
                "{} van {} mAh",
                capacity(sys.q_rem_mah),
                capacity(sys.q_full_mah)
            ),
            w::FG,
        ),
        item("Ankerstatus accumeter", anchor, w::FG),
    ]
}

pub struct SystemPage {
    width: i32,
    height: i32,
    tab: Tab,
    nav: [Button; 4],
    actions: [Button; 4],
    list: ListView,
    selected: Option<String>,
    message: String,
    ram_meter: Option<(usize, f64)>,
    requests: Sender<Request>,
    results: Receiver<Snapshot>,
    pending: Option<Tab>,
    next_update: f64,
}

impl Default for SystemPage {
    fn default() -> Self {
        Self::new(720, 1600, Box::new(LinuxSystemApi))
    }
}

impl SystemPage {
    pub fn new(width: i32, height: i32, api: Box<dyn SystemApi>) -> Self {
        // Init scripts and DNS timeouts may take seconds. Only tick applies results to the UI.
        let (requests, jobs) = mpsc::channel::<Request>();
        let (done, results) = mpsc::channel();
        std::thread::spawn(move || {
            while let Ok(job) = jobs.recv() {
                if done.send(job.run(api.as_ref())).is_err() {
                    break;
                }
            }
        });
        let empty = rect(0, 0, 0, 0);
        let mut page = Self {
            width,
            height,
            tab: Tab::Services,
            nav: ["Services", "Systeem", "Logs", "Vernieuw"].map(|s| Button::new(empty, s)),
            actions: ["Start", "Stop", "Herstart", "Annuleren"]
                .map(|s| Button::new(empty, s).color(w::PANEL_HI)),
            list: ListView::new(empty),
            selected: None,
            message: String::new(),
            ram_meter: None,
            requests,
            results,
            pending: None,
            next_update: 0.0,
        };
        page.resize(width, height);
        page.refresh();
        page
    }

    pub fn resize(&mut self, width: i32, height: i32) {
        self.width = width.max(1);
        self.height = height.max(1);
        let row = ((self.height - BAR_H) / 8).clamp(32, 88);
        for (i, b) in self.nav.iter_mut().enumerate() {
            let x = self.width / 4 * i as i32;
            b.rect = rect(x + 2, BAR_H + 4, self.width / 4 - 4, row - 8);
            b.pressed = false;
        }
        let top = BAR_H + row + 44;
        self.list.rect = rect(0, top, self.width, (self.height - top).max(0));
        self.list.start = None;
        self.list.pressed = None;
        self.list.offset = self
            .list
            .offset
            .min((self.list.items.len() as i32 * self.list.row_h - self.list.rect.h).max(0));
        for (i, b) in self.actions.iter_mut().enumerate() {
            b.rect = rect(
                8 + (i as i32 % 2) * (self.width / 2),
                top + 50 + (i as i32 / 2) * row,
                self.width / 2 - 16,
                row - 4,
            );
            b.pressed = false;
        }
    }

    fn submit(&mut self, job: Request) {
        if self.requests.send(job).is_ok() {
            self.pending = Some(self.tab);
        } else {
            self.message = "Systeemgegevens niet beschikbaar".into();
        }
    }

    pub fn refresh(&mut self) {
        self.selected = None;
        self.message.clear();
        if self.pending.is_none() {
            self.submit(Request::Read(self.tab))
        }
    }

    fn accept(&mut self, snapshot: Snapshot, now: f64) {
        let requested = self.pending.take();
        if requested != Some(self.tab) {
            self.refresh();
            return;
        }
        self.next_update = now + 15.0;
        let rows = match snapshot {
            Snapshot::Services(result, message) => {
                self.message = message.unwrap_or_default();
                match result {
                    Ok(entries) => entries.into_iter().map(service_item).collect(),
                    Err(_) => {
                        if !self.message.is_empty() {
                            self.message.push_str(" · ")
                        }
                        self.message.push_str("Servicelijst niet beschikbaar");
                        Vec::new()
                    }
                }
            }
            Snapshot::System(dns, sys) => {
                let rows = system_items(dns, &sys);
                self.ram_meter = rows
                    .iter()
                    .position(|r| r.text == "Werkgeheugen")
                    .filter(|_| sys.mem_total_mb > 0)
                    .map(|i| {
                        (
                            i,
                            sys.mem_used_mb.min(sys.mem_total_mb) as f64 / sys.mem_total_mb as f64,
                        )
                    });
                rows
            }
            Snapshot::Logs(lines) => lines
                .into_iter()
                .rev()
                .map(|s| item(s, "", w::FG))
                .collect(),
        };
        self.list.set_items(rows);
    }

    pub fn tick(&mut self, now: f64) -> bool {
        if self.pending.is_some() {
            match self.results.try_recv() {
                Ok(snapshot) => self.accept(snapshot, now),
                Err(mpsc::TryRecvError::Empty) => return false,
                Err(mpsc::TryRecvError::Disconnected) => {
                    self.pending = None;
                    self.message = "Systeemgegevens niet beschikbaar".into();
                    self.next_update = f64::INFINITY;
                }
            }
            return true;
        }
        if self.tab == Tab::System && now >= self.next_update {
            self.refresh();
            return true;
        }
        false
    }

    pub fn draw(&mut self, c: &mut Canvas, mid: &Font, small: &Font) {
        c.fill(0, BAR_H, self.width, self.height - BAR_H, w::BG);
        for (i, b) in self.nav.iter_mut().enumerate() {
            b.fg = if i == self.tab as usize {
                w::ACCENT
            } else {
                w::FG
            };
            b.draw(c, small);
        }
        let msg = if self.pending.is_some() {
            "Even geduld…"
        } else {
            &self.message
        };
        let r = self.list.rect;
        c.text(
            16,
            r.y - 36,
            msg,
            small,
            w::YELLOW,
            w::BG,
            1,
            Some(r.w - 32),
        );
        let title = if self.tab == Tab::Logs { small } else { mid };
        self.list.draw(c, title, small);
        if self.tab == Tab::System && self.list.offset == 0 && r.h >= self.list.row_h {
            if let Some(dns) = self.list.items.first() {
                let width = (c.text_width(&dns.text, mid, 1) + 16).min(r.w - 32);
                let badge = rect(12, r.y + 10, width, mid.h as i32 + 8);
                c.fill(badge.x, badge.y, badge.w, badge.h, dns.color);
                w::center_text(c, badge, &dns.text, mid, w::BG, dns.color, 1);
            }
        }
        if let Some((index, fraction)) = self.ram_meter {
            let bottom = r.y + (index as i32 + 1) * self.list.row_h - self.list.offset;
            if bottom <= r.y + r.h && bottom - self.list.row_h >= r.y {
                let bar = (r.w - 40).max(0);
                c.fill(20, bottom - 17, bar, 6, w::PANEL_HI);
                c.fill(
                    20,
                    bottom - 17,
                    (f64::from(bar) * fraction) as i32,
                    6,
                    w::ACCENT,
                );
            }
        }
        if let Some(name) = &self.selected {
            let end = self.actions[3].rect;
            c.fill(0, r.y, r.w, end.y + end.h - r.y + 8, w::PANEL);
            c.text(16, r.y + 10, name, mid, w::FG, w::PANEL, 1, Some(r.w - 32));
            for b in &self.actions {
                b.draw(c, small)
            }
        }
    }

    pub fn touch(&mut self, ev: Gesture) -> bool {
        for i in 0..self.nav.len() {
            let (handled, clicked) = self.nav[i].touch(ev);
            if clicked {
                if let Some(tab) = [Tab::Services, Tab::System, Tab::Logs].get(i).copied() {
                    if self.tab != tab {
                        self.tab = tab;
                        self.list.set_items(Vec::new());
                        self.list.offset = 0;
                        self.list.row_h = if tab == Tab::Logs { 58 } else { 100 };
                        self.ram_meter = None;
                    }
                }
                self.refresh();
            }
            if handled {
                return true;
            }
        }
        if self.selected.is_some() {
            for (i, b) in self.actions.iter_mut().enumerate() {
                let (_, clicked) = b.touch(ev);
                if clicked {
                    let name = self.selected.take().expect("open action panel");
                    if let Some(&action) = [
                        ServiceAction::Start,
                        ServiceAction::Stop,
                        ServiceAction::Restart,
                    ]
                    .get(i)
                    {
                        self.submit(Request::Control(name, action));
                    }
                    break;
                }
            }
            return true;
        }
        let (handled, clicked) = self.list.touch(ev);
        if self.tab == Tab::Services && self.pending.is_none() {
            if let Some(i) = clicked {
                self.selected = Some(self.list.items[i].text.clone());
                for b in &mut self.actions {
                    b.pressed = false
                }
            }
        }
        handled
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{Arc, Mutex};
    use std::time::Duration;

    fn temp_dir(label: &str) -> std::path::PathBuf {
        use std::os::unix::fs::DirBuilderExt;
        let dir = std::env::temp_dir().join(format!("i14-services-{}-{label}", std::process::id()));
        fs::DirBuilder::new().mode(0o700).create(&dir).unwrap();
        dir
    }

    #[test]
    fn command_bounds_both_pipes_and_disconnects_stdin() {
        let run = |script: &str| {
            bounded_output(
                Command::new("sh").args(["-c", script]),
                Duration::from_secs(2),
                4,
            )
        };
        let result = run("read x || printf 1234; printf abcd >&2").unwrap();
        assert_eq!(result.stdout, b"1234");
        assert_eq!(result.stderr, b"abcd");
        for script in ["printf 12345", "printf 12345 >&2"] {
            assert!(run(script).unwrap_err().to_string().contains("te groot"));
        }
    }

    #[test]
    fn deadline_covers_running_child_and_inherited_pipes_after_exit() {
        for script in [
            "exec sleep 5",
            "sleep 5 & exit 0",
            "exec 1>&- 2>&-; exec sleep 5",
        ] {
            let start = Instant::now();
            let err = bounded_output(
                Command::new("sh").args(["-c", script]),
                Duration::from_millis(100),
                128,
            )
            .unwrap_err();
            assert_eq!(err.kind(), io::ErrorKind::TimedOut);
            assert!(start.elapsed() < Duration::from_secs(3));
        }
    }

    #[test]
    fn log_tail_caps_bytes_and_rejects_special_files() {
        let dir = temp_dir("logs");
        let path = dir.join("messages");
        let mut content = vec![b'a'; CAPTURE_LIMIT + 100];
        content.extend(b"newest");
        fs::write(&path, content).unwrap();
        let tail = log_tail(&path).unwrap();
        assert_eq!(tail.len(), CAPTURE_LIMIT);
        assert!(tail.ends_with("newest"));
        let link = dir.join("link");
        std::os::unix::fs::symlink(path, &link).unwrap();
        assert!(log_tail(&link).is_err());
        let fifo = dir.join("fifo");
        let c_path = std::ffi::CString::new(fifo.as_os_str().as_encoded_bytes()).unwrap();
        assert_eq!(unsafe { libc::mkfifo(c_path.as_ptr(), 0o600) }, 0);
        assert!(log_tail(&fifo).is_err());
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn dns_policy_uses_generated_config_before_source_and_distinguishes_unknown() {
        let etc = temp_dir("dns");
        assert_eq!(configured_clients(&etc), None);
        assert_eq!(
            system_items(DnsStatus::default(), &SysTelemetry::default())[1].sub,
            "onbekend"
        );
        let dir = etc.join("unbound");
        let dropins = dir.join("unbound.conf.d");
        fs::create_dir_all(&dropins).unwrap();
        fs::write(dir.join("dns-clients.conf"), "192.0.2.0/24").unwrap();
        assert_eq!(configured_clients(&etc), Some(1));
        let main = dir.join("unbound.conf");
        fs::write(&main, "access-control: 127.0.0.0/8 allow\naccess-control: ::1/128 allow\naccess-control: 0.0.0.0/0 refuse").unwrap();
        let fragment = dropins.join("clients.conf");
        fs::write(&fragment, "access-control: 192.0.2.0/24 allow # test").unwrap();
        assert_eq!(configured_clients(&etc), Some(0));
        fs::write(
            main,
            "include: unbound.conf.d/*.conf\naccess-control: 198.51.100.0/24 allow",
        )
        .unwrap();
        assert_eq!(configured_clients(&etc), Some(2));
        fs::remove_file(&fragment).unwrap();
        fs::create_dir(fragment).unwrap();
        assert_eq!(configured_clients(&etc), None);
        fs::remove_dir_all(etc).unwrap();
    }

    #[test]
    fn openrc_runlevels_states_and_supervised_uptime() {
        let entries = parse_rc_status("Runlevel: boot\n dns  [ started 00:04:25 (1) ]\nRunlevel: default\n wifi [ stopped ]\n log [ crashed ]\nDynamic Runlevel: manual\n other [ starting ]\n invalid name [ started ]\n bad []\n missing [ crashed\n");
        assert_eq!(
            entries
                .iter()
                .map(|e| (e.name.as_str(), e.runlevel.as_str(), e.state.clone()))
                .collect::<Vec<_>>(),
            vec![
                ("dns", "boot", ServiceState::Started),
                ("wifi", "default", ServiceState::Stopped),
                ("log", "default", ServiceState::Crashed),
                ("other", "manual", ServiceState::Other("starting".into())),
            ]
        );
        assert!(parse_rc_status("").is_empty());
    }

    #[test]
    fn invalid_names_never_reach_openrc() {
        for name in [
            "",
            "-a",
            "--help",
            "svc;id",
            "$(id)",
            "svc/name",
            "../foo",
            "s vc",
            "s\nvc",
            "s\0vc",
            "café",
            &"x".repeat(65),
        ] {
            assert!(!validate_service_name(name));
            assert_eq!(
                LinuxSystemApi
                    .control_service(name, ServiceAction::Start)
                    .unwrap_err()
                    .kind(),
                io::ErrorKind::InvalidInput
            );
        }
        for name in ["net.eth0", "_a-B9", &"x".repeat(64)] {
            assert!(validate_service_name(name))
        }
        assert_eq!(
            [
                ServiceAction::Start,
                ServiceAction::Stop,
                ServiceAction::Restart
            ]
            .map(ServiceAction::argument),
            ["start", "stop", "restart"]
        );
    }

    #[test]
    fn available_memory_takes_precedence_and_old_kernels_have_a_fallback() {
        let old = "Cached: 1024 kB\nMemTotal: 8192 kB\nBuffers: 512 kB\nMemFree: 512 kB\n";
        assert_eq!(parse_meminfo(old), Some((6, 8)));
        assert_eq!(
            parse_meminfo(&format!("{old}MemAvailable: 4096 kB\n")),
            Some((4, 8))
        );
        for bad in [
            "",
            "MemTotal: 1000 kB",
            "MemTotal: 1024 kB\nMemAvailable: 1025 kB",
            "MemTotal: 1024 MB\nMemAvailable: 4 kB",
        ] {
            assert_eq!(parse_meminfo(bad), None);
        }
    }

    #[test]
    fn load_temperatures_and_client_counts() {
        assert_eq!(
            parse_loadavg("0.01 1.23 4.56 1/6 71"),
            ("0.01".into(), "1.23".into())
        );
        assert_eq!(parse_loadavg("NaN"), ("?".into(), "?".into()));
        assert_eq!(parse_temp_millideg("285\n"), Some(28.5));
        assert_eq!(parse_temp_millideg("42500"), Some(42.5));
        assert_eq!(parse_temp_millideg("bad"), None);
        assert_eq!(parse_batt_temp_decideg("-25"), Some(-2.5));
        assert_eq!(parse_thermal_millideg("-500"), Some(-0.5));
        assert_eq!(
            parse_dns_clients_count(" # comment\n\n192.0.2.0/24 # test\n 198.51.100.1/32\n"),
            2
        );
    }

    #[test]
    fn dns_health_requires_the_local_test_answer() {
        assert!(health_answer(
            "nslookup",
            "Server: 127.0.0.1\nName: i14-health.invalid\nAddress 1: 192.0.2.1"
        ));
        for wrong in [
            "Address: 192.0.2.1",
            "Name: other.invalid\nAddress: 192.0.2.1",
            "Name: i14-health.invalid\nAddress: 192.0.2.10",
        ] {
            assert!(!health_answer("nslookup", wrong));
        }
        let rr = "i14-health.invalid. 60 IN A 192.0.2.1";
        assert!(health_answer("dig", rr));
        assert!(health_answer("drill", &format!(";; ANSWER SECTION:\n{rr}")));
        assert!(!health_answer(
            "drill",
            &format!(";; ADDITIONAL SECTION:\n{rr}")
        ));
    }

    #[derive(Default)]
    struct Fake {
        actions: Arc<Mutex<Vec<(String, ServiceAction)>>>,
    }

    impl SystemApi for Fake {
        fn list_services(&self) -> io::Result<Vec<ServiceEntry>> {
            let stopped = self
                .actions
                .lock()
                .unwrap()
                .last()
                .is_some_and(|(_, a)| *a == ServiceAction::Stop);
            Ok(vec![ServiceEntry {
                name: "unbound".into(),
                runlevel: "default".into(),
                state: if stopped {
                    ServiceState::Stopped
                } else {
                    ServiceState::Started
                },
            }])
        }

        fn control_service(&self, name: &str, action: ServiceAction) -> io::Result<String> {
            self.actions.lock().unwrap().push((name.into(), action));
            Ok("Uitgevoerd".into())
        }

        fn dns_status(&self) -> DnsStatus {
            DnsStatus {
                unbound_running: true,
                health_ok: true,
                health_detail: "Testrecord gevonden".into(),
                client_cidrs_count: Some(3),
            }
        }

        fn telemetry(&self) -> SysTelemetry {
            SysTelemetry {
                cpu_load_1m: "0.12".into(),
                cpu_load_5m: "0.34".into(),
                mem_used_mb: 32,
                mem_total_mb: 128,
                gauge_mode: Some("hw_car".into()),
                anchored: Some(false),
                ..SysTelemetry::default()
            }
        }

        fn recent_logs(&self, n: usize) -> Vec<String> {
            (0..n).map(|i| format!("Regel {i}")).collect()
        }
    }

    fn tap(page: &mut SystemPage, r: w::Rect) {
        let (x, y) = (r.x + 4, r.y + 4);
        assert!(page.touch(Gesture::Down(x, y)));
        assert!(page.touch(Gesture::Up(x, y)));
    }

    fn settle(page: &mut SystemPage) {
        while page.pending.is_some() {
            let s = page.results.recv_timeout(Duration::from_secs(3)).unwrap();
            page.accept(s, 0.0);
        }
    }

    #[test]
    fn panel_actions_are_explicit_and_refresh_the_service_state() {
        let fake = Fake::default();
        let actions = fake.actions.clone();
        let mut page = SystemPage::new(720, 1600, Box::new(fake));
        let mut c = Canvas::new(720, 1600, None);
        let f = Font::parse(&crate::font::tests::tiny()).unwrap();
        settle(&mut page);
        for index in [3, 0, 1, 2] {
            let list = page.list.rect;
            tap(&mut page, list);
            assert_eq!(page.selected.as_deref(), Some("unbound"));
            page.draw(&mut c, &f, &f);
            let b = page.actions[index].rect;
            tap(&mut page, b);
            assert!(page.selected.is_none());
            if index == 3 {
                assert!(page.pending.is_none() && actions.lock().unwrap().is_empty());
            } else {
                settle(&mut page);
                assert_eq!(page.message, "Uitgevoerd");
                assert_eq!(
                    page.list.items[0].color,
                    if index == 1 { w::DIM } else { w::GREEN }
                );
            }
        }
        assert_eq!(
            *actions.lock().unwrap(),
            [
                ServiceAction::Start,
                ServiceAction::Stop,
                ServiceAction::Restart
            ]
            .map(|a| ("unbound".into(), a))
        );
    }

    #[test]
    fn tab_switches_refresh_visible_content_and_render_at_multiple_sizes() {
        let mut page = SystemPage::new(720, 1600, Box::new(Fake::default()));
        let f = Font::parse(&crate::font::tests::tiny()).unwrap();
        for (width, height) in [(720, 1600), (400, 620)] {
            let mut c = Canvas::new(width, height, None);
            c.clear(w::RED);
            page.resize(width as i32, height as i32);
            for index in [0, 1, 2, 3] {
                let nav = page.nav[index].rect;
                tap(&mut page, nav);
                settle(&mut page);
                page.draw(&mut c, &f, &f);
                assert_eq!(c.pixel(0, 0), w::RED);
                match index {
                    0 => assert_eq!(page.list.items[0].text, "unbound"),
                    1 => {
                        assert_eq!(page.list.items[0].color, w::GREEN);
                        assert_eq!(page.list.items[1].sub, "3");
                        assert!(page.list.items.iter().any(|it| it.sub == "Niet verankerd"));
                        assert_eq!(page.ram_meter.unwrap().1, 0.25);
                        assert!(!page.tick(14.0));
                        assert!(page.tick(15.0));
                    }
                    _ => {
                        assert_eq!(page.list.items[0].text, "Regel 199");
                        let y = page.list.rect.y + 180;
                        page.touch(Gesture::Down(30, y));
                        page.touch(Gesture::Move(30, y - 120));
                        page.touch(Gesture::Up(30, y - 120));
                        assert!(page.list.offset > 0);
                    }
                }
            }
        }
    }
}
