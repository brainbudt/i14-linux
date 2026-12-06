//! Docker Hub browsing is independent of the selected container host.
use crate::app::BAR_H;
use crate::canvas::Canvas;
use crate::font::Font;
use crate::input::{Gesture, Key, KeyName};
use crate::widgets::{self as w, rect, Button, Item, Keyboard, ListView, TextField};
use serde_json::{json, Value};
use std::fs::{self, OpenOptions};
use std::io::{self, Read, Write};
use std::os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{
    atomic::{AtomicU64, Ordering},
    mpsc, Arc,
};
use std::time::Duration;

pub const CONFIG_PATH: &str = "/mnt/data/media/0/i14-linux/docker.json";
const STOCK: &str = "Kernel 3.18 op de I14 mist namespaces en cgroups. Kies een SSH-host voor containers. Docker Hub werkt ook lokaal.";
const ARCHES: [&str; 3] = ["arm64", "amd64", "alle"];
const POLICIES: [&str; 3] = ["unless-stopped", "no", "always"];
type Reply<T> = Result<T, String>;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DockerMode {
    Local,
    RemoteSsh,
}
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DockerConfig {
    pub mode: DockerMode,
    pub ssh_target: String,
    pub ssh_port: u16,
    pub preferred_arch: String,
}
impl Default for DockerConfig {
    fn default() -> Self {
        Self {
            mode: DockerMode::Local,
            ssh_target: String::new(),
            ssh_port: 22,
            preferred_arch: "arm64".into(),
        }
    }
}
impl DockerConfig {
    pub fn load(path: impl AsRef<Path>) -> Self {
        Self::try_load(path.as_ref()).unwrap_or_default()
    }

    fn try_load(path: &Path) -> io::Result<Self> {
        let file = match crate::files::open_regular(path) {
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(Self::default()),
            other => other?,
        };
        let meta = file.metadata()?;
        if meta.mode() & 0o026 != 0 || meta.uid() != unsafe { libc::geteuid() } {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "Onveilige eigenaar of rechten van docker.json.",
            ));
        }
        const LIMIT: usize = 16 * 1024;
        let mut bytes = Vec::new();
        file.take(LIMIT as u64 + 1).read_to_end(&mut bytes)?;
        let invalid =
            || io::Error::new(io::ErrorKind::InvalidData, "Ongeldige Docker-instellingen.");
        if bytes.len() > LIMIT {
            return Err(invalid());
        }
        let v: Value = serde_json::from_slice(&bytes).map_err(|_| invalid())?;
        let cfg = Self {
            mode: match v["mode"].as_str() {
                Some("local") => DockerMode::Local,
                Some("remote_ssh") => DockerMode::RemoteSsh,
                _ => return Err(invalid()),
            },
            ssh_target: v["ssh_target"].as_str().ok_or_else(invalid)?.into(),
            ssh_port: v["ssh_port"]
                .as_u64()
                .and_then(|n| u16::try_from(n).ok())
                .ok_or_else(invalid)?,
            preferred_arch: v["preferred_arch"].as_str().ok_or_else(invalid)?.into(),
        };
        cfg.validate().map_err(|_| invalid())?;
        Ok(cfg)
    }
    fn validate(&self) -> Reply<()> {
        if (self.mode == DockerMode::RemoteSsh || !self.ssh_target.is_empty())
            && !validate_ssh_target(&self.ssh_target)
        {
            return Err("Vul een geldige SSH-host in, bijvoorbeeld gebruiker@server.".into());
        }
        if self.ssh_port == 0 || !ARCHES.contains(&self.preferred_arch.as_str()) {
            return Err("Ongeldige poort of architectuur.".into());
        }
        Ok(())
    }
    pub fn save(&self, path: impl AsRef<Path>) -> io::Result<()> {
        self.validate()
            .map_err(|e| io::Error::new(io::ErrorKind::InvalidInput, e))?;
        let path = path.as_ref();
        let dir = path
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or(Path::new("."));
        fs::create_dir_all(dir)?;
        static SERIAL: AtomicU64 = AtomicU64::new(0);
        let (tmp, mut file) = loop {
            let tmp = dir.join(format!(
                ".docker-{}-{}",
                std::process::id(),
                SERIAL.fetch_add(1, Ordering::Relaxed)
            ));
            match OpenOptions::new()
                .create_new(true)
                .write(true)
                .mode(0o600)
                .open(&tmp)
            {
                Ok(f) => break (tmp, f),
                Err(e) if e.kind() == io::ErrorKind::AlreadyExists => continue,
                Err(e) => return Err(e),
            }
        };
        let result = (|| {
            file.set_permissions(fs::Permissions::from_mode(0o600))?;
            let mode = match self.mode {
                DockerMode::Local => "local",
                DockerMode::RemoteSsh => "remote_ssh",
            };
            writeln!(
                file,
                "{}",
                json!({"mode":mode,"ssh_target":self.ssh_target,"ssh_port":self.ssh_port,"preferred_arch":self.preferred_arch})
            )?;
            file.sync_all()?;
            fs::rename(&tmp, path)
        })();
        if result.is_err() {
            let _ = fs::remove_file(tmp);
        }
        result?;
        fs::File::open(dir)?.sync_all()
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HubRepo {
    pub name: String,
    pub description: String,
    pub star_count: u64,
    pub is_official: bool,
    pub pull_count: u64,
}
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HubTag {
    pub name: String,
    pub full_size: Option<u64>,
    pub architectures: Vec<String>,
    pub last_updated: String,
}
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ContainerInfo {
    pub id: String,
    pub name: String,
    pub image: String,
    pub status: String,
    pub state: String,
    pub ports: String,
}
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct InstallSpec {
    pub image: String,
    pub tag: String,
    pub container_name: String,
    pub ports: Vec<String>,
    pub env: Vec<String>,
    pub restart_policy: String,
}

fn repo_component(s: &str) -> bool {
    let mut rest = s.as_bytes();
    loop {
        let n = rest
            .iter()
            .take_while(|b| b.is_ascii_lowercase() || b.is_ascii_digit())
            .count();
        if n == 0 {
            return false;
        }
        rest = &rest[n..];
        rest = match rest {
            [] => return true,
            [b'.' | b'_', tail @ ..] if !rest.starts_with(b"__") => tail,
            [b'_', b'_', tail @ ..] => tail,
            [b'-', ..] => &rest[rest.iter().take_while(|&&b| b == b'-').count()..],
            _ => return false,
        };
    }
}
pub fn validate_image_name(s: &str) -> bool {
    s.len() <= 255 && s.split('/').count() <= 2 && s.split('/').all(repo_component)
}
pub fn validate_tag(s: &str) -> bool {
    (1..=128).contains(&s.len())
        && !s.starts_with(['.', '-'])
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b))
}
pub fn validate_container_name(s: &str) -> bool {
    (1..=255).contains(&s.len())
        && s.as_bytes()[0].is_ascii_alphanumeric()
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b))
}
pub fn validate_container_id(s: &str) -> bool {
    (12..=64).contains(&s.len()) && s.bytes().all(|b| b.is_ascii_hexdigit())
}
fn port(s: &str) -> Option<u16> {
    s.bytes()
        .all(|b| b.is_ascii_digit())
        .then(|| s.parse::<u16>().ok())
        .flatten()
        .filter(|&n| n != 0)
}
pub fn validate_port_spec(s: &str) -> bool {
    let addr = s
        .strip_suffix("/udp")
        .or_else(|| s.strip_suffix("/tcp"))
        .unwrap_or(s);
    let parts: Vec<_> = addr.split(':').collect();
    match parts.as_slice() {
        [a, b] => port(a).is_some() && port(b).is_some(),
        [ip, a, b] => {
            ip.parse::<std::net::Ipv4Addr>().is_ok() && port(a).is_some() && port(b).is_some()
        }
        _ => false,
    }
}
pub fn validate_env_var(s: &str) -> bool {
    let Some((k, v)) = s.split_once('=') else {
        return false;
    };
    !k.is_empty()
        && !k.as_bytes()[0].is_ascii_digit()
        && k.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_')
        && v.bytes()
            .all(|b| b.is_ascii_alphanumeric() || b" _-./:=,@%+".contains(&b))
}
pub fn validate_ssh_target(s: &str) -> bool {
    let (user, host) = s.split_once('@').map_or((None, s), |(u, h)| (Some(u), h));
    s.len() <= 255
        && user.is_none_or(|u| {
            !u.is_empty()
                && !u.starts_with('-')
                && u.bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b))
        })
        && host.split('.').all(|h| {
            (1..=63).contains(&h.len())
                && !h.starts_with('-')
                && !h.ends_with('-')
                && h.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
        })
}
pub fn url_encode(s: &str) -> String {
    use std::fmt::Write;
    let mut out = String::new();
    for b in s.bytes() {
        if b.is_ascii_alphanumeric() || b"-._~".contains(&b) {
            out.push(b as char);
        } else {
            write!(out, "%{b:02X}").unwrap();
        }
    }
    out
}
fn string(v: &Value, key: &str) -> String {
    v[key].as_str().unwrap_or_default().into()
}
fn hub_results(json: &str) -> Reply<Vec<Value>> {
    let mut v: Value =
        serde_json::from_str(json).map_err(|_| "Docker Hub gaf onleesbare gegevens terug.")?;
    v.get_mut("results")
        .and_then(Value::as_array_mut)
        .map(std::mem::take)
        .ok_or_else(|| "Resultaten ontbreken in het antwoord van Docker Hub.".into())
}
pub fn parse_hub_search_json(json: &str) -> Reply<Vec<HubRepo>> {
    Ok(hub_results(json)?
        .iter()
        .filter_map(|v| {
            let name = v["repo_name"].as_str().filter(|s| validate_image_name(s))?;
            Some(HubRepo {
                name: name.into(),
                description: string(v, "short_description"),
                star_count: v["star_count"].as_u64().unwrap_or(0),
                is_official: v["is_official"] == true || v["is_official"] == 1,
                pull_count: v["pull_count"].as_u64().unwrap_or(0),
            })
        })
        .collect())
}
pub fn parse_hub_tags_json(json: &str) -> Reply<Vec<HubTag>> {
    Ok(hub_results(json)?
        .iter()
        .filter_map(|v| {
            let name = v["name"].as_str().filter(|s| validate_tag(s))?;
            let mut architectures = Vec::new();
            for arch in v["images"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(|i| i["architecture"].as_str())
            {
                if !architectures.iter().any(|a| a == arch) {
                    architectures.push(arch.into());
                }
            }
            Some(HubTag {
                name: name.into(),
                full_size: v["full_size"].as_u64(),
                architectures,
                last_updated: string(v, "last_updated"),
            })
        })
        .collect())
}
pub fn parse_docker_ps_jsonl(output: &str) -> Vec<ContainerInfo> {
    output
        .lines()
        .filter_map(|line| {
            let v: Value = serde_json::from_str(line).ok()?;
            let id = v["ID"].as_str().filter(|s| validate_container_id(s))?;
            Some(ContainerInfo {
                id: id.into(),
                name: string(&v, "Names"),
                image: string(&v, "Image"),
                status: string(&v, "Status"),
                state: string(&v, "State"),
                ports: string(&v, "Ports"),
            })
        })
        .collect()
}
pub fn build_docker_run_args(spec: &InstallSpec) -> Reply<Vec<String>> {
    if !validate_image_name(&spec.image) || !validate_tag(&spec.tag) {
        return Err("Ongeldige image-naam of tag.".into());
    }
    let mut args = vec!["run".into(), "-d".into()];
    if !spec.container_name.is_empty() {
        if !validate_container_name(&spec.container_name) {
            return Err("Ongeldige containernaam.".into());
        }
        args.extend(["--name".into(), spec.container_name.clone()]);
    }
    for p in &spec.ports {
        if !validate_port_spec(p) {
            return Err("Ongeldige poortkoppeling. Gebruik bijvoorbeeld 8080:80.".into());
        }
        args.extend(["-p".into(), p.clone()]);
    }
    for var in &spec.env {
        if !validate_env_var(var) {
            return Err("Ongeldige omgevingsvariabele.".into());
        }
        args.extend(["-e".into(), var.clone()]);
    }
    if !POLICIES.contains(&spec.restart_policy.as_str()) {
        return Err("Ongeldig herstartbeleid.".into());
    }
    args.extend([
        "--restart".into(),
        spec.restart_policy.clone(),
        format!("{}:{}", spec.image, spec.tag),
    ]);
    Ok(args)
}

pub trait DockerHubApi: Send + Sync {
    fn search(&self, query: &str) -> Reply<Vec<HubRepo>>;
    fn tags(&self, repo: &str) -> Reply<Vec<HubTag>>;
}
pub struct CurlDockerHubApi;

struct Output {
    stdout: String,
    stderr: String,
}
fn execute(cmd: &mut Command, seconds: u64) -> io::Result<Output> {
    let out = crate::services::bounded_output(cmd, Duration::from_secs(seconds), 2 * 1024 * 1024)?;
    let stderr = String::from_utf8_lossy(&out.stderr);
    if !out.status.success() {
        return Err(io::Error::other(format!(
            "Opdracht mislukt ({}). {}",
            out.status,
            stderr.trim().chars().take(320).collect::<String>()
        )));
    }
    Ok(Output {
        stdout: String::from_utf8_lossy(&out.stdout).into_owned(),
        stderr: stderr.into_owned(),
    })
}
fn fetch(url: &str) -> Reply<String> {
    let mut curl = Command::new("curl");
    let res = execute(curl.args(["-fsSL", "--max-time", "10", "--", url]), 12);
    let res = match res {
        Err(e) if e.kind() == io::ErrorKind::NotFound => {
            execute(Command::new("wget").args(["-qO-", "-T", "10", url]), 12)
        }
        other => other,
    };
    res.map(|o| o.stdout)
        .map_err(|e| format!("Docker Hub is niet bereikbaar. {e}"))
}
impl DockerHubApi for CurlDockerHubApi {
    fn search(&self, query: &str) -> Reply<Vec<HubRepo>> {
        if query.trim().is_empty() || query.len() > 512 || query.chars().any(char::is_control) {
            return Err("Vul een zoekterm in.".into());
        }
        parse_hub_search_json(&fetch(&format!(
            "https://hub.docker.com/v2/search/repositories/?query={}&page_size=50",
            url_encode(query.trim())
        ))?)
    }
    fn tags(&self, repo: &str) -> Reply<Vec<HubTag>> {
        if !validate_image_name(repo) {
            return Err("Ongeldige repositorynaam.".into());
        }
        let repo = qualified_repo(repo);
        parse_hub_tags_json(&fetch(&format!(
            "https://hub.docker.com/v2/repositories/{repo}/tags?page_size=100"
        ))?)
    }
}
fn qualified_repo(name: &str) -> String {
    if name.contains('/') {
        name.into()
    } else {
        format!("library/{name}")
    }
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ContainerAction {
    Start,
    Stop,
    Restart,
    Remove,
}
pub trait ContainerApi: Send + Sync {
    fn probe(&self, cfg: &DockerConfig) -> Reply<String>;
    fn list(&self, cfg: &DockerConfig) -> Reply<Vec<ContainerInfo>>;
    fn action(&self, cfg: &DockerConfig, id: &str, act: ContainerAction) -> Reply<String>;
    fn logs(&self, cfg: &DockerConfig, id: &str, tail: usize) -> Reply<Vec<String>>;
    fn install(&self, cfg: &DockerConfig, spec: &InstallSpec) -> Reply<String>;
}
pub struct CliContainerApi;
fn command(cfg: &DockerConfig, engine: &str, args: &[&str]) -> Reply<Command> {
    cfg.validate()?;
    if cfg.mode == DockerMode::Local {
        let mut cmd = Command::new(engine);
        // An inherited Docker context must not redirect a local operation over SSH.
        cmd.env_remove("DOCKER_HOST")
            .env_remove("DOCKER_CONTEXT")
            .env_remove("CONTAINER_HOST")
            .env_remove("CONTAINER_CONNECTION");
        if engine == "docker" {
            cmd.args(["--context", "default"]);
        } else {
            cmd.arg("--remote=false");
        }
        cmd.args(args);
        Ok(cmd)
    } else {
        let mut cmd = Command::new("ssh");
        cmd.args([
            "-T",
            "-o",
            "BatchMode=yes",
            "-o",
            "ConnectTimeout=5",
            "-p",
            &cfg.ssh_port.to_string(),
            "--",
            &cfg.ssh_target,
            "env",
            "-u",
            "DOCKER_HOST",
            "-u",
            "DOCKER_CONTEXT",
            engine,
            "--context",
            "default",
        ]);
        // OpenSSH joins the remote argv with spaces. Quote each word, including Go templates.
        for arg in args {
            cmd.arg(format!("'{}'", arg.replace('\'', "'\"'\"'")));
        }
        Ok(cmd)
    }
}
fn engine(cfg: &DockerConfig) -> Reply<&'static str> {
    cfg.validate()?;
    if cfg.mode == DockerMode::RemoteSsh {
        return Ok("docker");
    }
    if fs::read_to_string("/proc/sys/kernel/osrelease").is_ok_and(|s| s.starts_with("3.18.")) {
        return Err(STOCK.into());
    }
    for engine in ["docker", "podman"] {
        if execute(&mut command(cfg, engine, &["info"])?, 10).is_ok() {
            return Ok(engine);
        }
    }
    Err(
        "Geen lokale containerdienst bereikbaar. Start Docker of Podman, of kies een SSH-host."
            .into(),
    )
}
fn invoke(cfg: &DockerConfig, engine: &str, args: &[&str], seconds: u64) -> Reply<Output> {
    execute(&mut command(cfg, engine, args)?, seconds)
        .map_err(|e| format!("Containeropdracht mislukt. {e}"))
}
fn check_id(id: &str) -> Reply<()> {
    validate_container_id(id)
        .then_some(())
        .ok_or_else(|| "Ongeldig container-ID.".into())
}
impl ContainerApi for CliContainerApi {
    fn probe(&self, cfg: &DockerConfig) -> Reply<String> {
        let engine = engine(cfg)?;
        if cfg.mode == DockerMode::RemoteSsh {
            invoke(
                cfg,
                engine,
                &["version", "--format", "{{.Server.Version}}"],
                15,
            )?;
        }
        Ok(format!("Verbinding met {engine} geslaagd."))
    }
    fn list(&self, cfg: &DockerConfig) -> Reply<Vec<ContainerInfo>> {
        let engine = engine(cfg)?;
        // Podman's JSON representation uses different names/types. Its report fields
        // provide the same printable values as Docker, including formatted port mappings.
        let format = if engine == "podman" {
            r#"{"ID":{{json .ID}},"Names":{{json .Names}},"Image":{{json .Image}},"State":{{json .State}},"Status":{{json .Status}},"Ports":{{json .Ports}}}"#
        } else {
            "{{json .}}"
        };
        let out = invoke(cfg, engine, &["ps", "-a", "--format", format], 20)?;
        let rows = parse_docker_ps_jsonl(&out.stdout);
        if rows.len() != out.stdout.lines().filter(|s| !s.trim().is_empty()).count() {
            return Err("De containerlijst is onleesbaar.".into());
        }
        Ok(rows)
    }
    fn action(&self, cfg: &DockerConfig, id: &str, act: ContainerAction) -> Reply<String> {
        check_id(id)?;
        let (arg, msg) = match act {
            ContainerAction::Start => ("start", "Container gestart."),
            ContainerAction::Stop => ("stop", "Container gestopt."),
            ContainerAction::Restart => ("restart", "Container herstart."),
            ContainerAction::Remove => ("rm", "Container verwijderd."),
        };
        invoke(cfg, engine(cfg)?, &[arg, id], 60)?;
        Ok(msg.into())
    }
    fn logs(&self, cfg: &DockerConfig, id: &str, tail: usize) -> Reply<Vec<String>> {
        check_id(id)?;
        let out = invoke(
            cfg,
            engine(cfg)?,
            &["logs", "--tail", &tail.min(1000).to_string(), id],
            25,
        )?;
        Ok(out
            .stdout
            .lines()
            .chain(out.stderr.lines())
            .map(str::to_string)
            .collect())
    }
    fn install(&self, cfg: &DockerConfig, spec: &InstallSpec) -> Reply<String> {
        let mut run = build_docker_run_args(spec)?;
        // Pin Hub as the registry, including when Podman uses short-name aliases.
        let image = format!("docker.io/{}:{}", qualified_repo(&spec.image), spec.tag);
        *run.last_mut().unwrap() = image.clone();
        let engine = engine(cfg)?;
        invoke(cfg, engine, &["pull", "--quiet", &image], 600)?;
        invoke(
            cfg,
            engine,
            &run.iter().map(String::as_str).collect::<Vec<_>>(),
            90,
        )?;
        Ok("Container geïnstalleerd.".into())
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Tab {
    Containers,
    Hub,
    Host,
}
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Field {
    Query,
    Name,
    Port,
    Target,
    SshPort,
}
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Control {
    Tab(Tab),
    Edit(Field),
    Done,
    Refresh,
    Search,
    Back,
    Policy,
    Install,
    Mode,
    Arch,
    Test,
    Save,
    Action(ContainerAction),
    Logs,
    Confirm,
    Close,
}
enum Outcome {
    Containers(Vec<ContainerInfo>),
    Repos(Vec<HubRepo>),
    Tags(String, Vec<HubTag>),
    Logs(Vec<String>),
    Changed(String),
    Tested(String),
}

pub struct DockerPage {
    width: i32,
    height: i32,
    path: PathBuf,
    cfg: DockerConfig,
    draft: DockerConfig,
    hub: Arc<dyn DockerHubApi>,
    runtime: Arc<dyn ContainerApi>,
    tab: Tab,
    notes: [String; 3],
    pending: [Option<mpsc::Receiver<Reply<Outcome>>>; 3],
    buttons: Vec<(Control, Button)>,
    list: ListView,
    fields: [TextField; 5],
    visible_fields: Vec<Field>,
    focus: Option<Field>,
    kb: Keyboard,
    containers: Vec<ContainerInfo>,
    selected: Option<ContainerInfo>,
    logs: Option<Vec<String>>,
    confirm: bool,
    repos: Vec<HubRepo>,
    repo: Option<String>,
    tags: Vec<HubTag>,
    tag: Option<String>,
    policy: usize,
    refresh_after_pending: bool,
    status_y: i32,
    list_visible: bool,
}
impl DockerPage {
    pub fn new(
        width: i32,
        height: i32,
        config_path: impl AsRef<Path>,
        hub: Box<dyn DockerHubApi>,
        runtime: Box<dyn ContainerApi>,
    ) -> Self {
        let path = config_path.as_ref().to_owned();
        let loaded = DockerConfig::try_load(&path);
        let warning = loaded.as_ref().err().map(|e| {
            format!("Docker-instellingen niet geladen. {e} Controleer de hostinstellingen.")
        });
        let cfg = loaded.unwrap_or_default();
        let r = rect(0, 0, 0, 0);
        let mut fields = [
            ("Zoekterm", 128),
            ("Containernaam (optioneel)", 255),
            ("Poort (bijv. 8080:80)", 48),
            ("SSH-host (gebruiker@server)", 255),
            ("SSH-poort", 5),
        ]
        .map(|(label, n)| TextField::new(r, label, false, n));
        fields[Field::Target as usize].value = cfg.ssh_target.clone();
        fields[Field::SshPort as usize].value = cfg.ssh_port.to_string();
        let mut p = Self {
            width,
            height,
            path,
            draft: cfg.clone(),
            cfg,
            hub: hub.into(),
            runtime: runtime.into(),
            tab: Tab::Containers,
            notes: Default::default(),
            pending: Default::default(),
            buttons: vec![],
            list: ListView::new(r),
            fields,
            visible_fields: vec![],
            focus: None,
            kb: Keyboard::new(width, height, false),
            containers: vec![],
            selected: None,
            logs: None,
            confirm: false,
            repos: vec![],
            repo: None,
            tags: vec![],
            tag: None,
            policy: 0,
            refresh_after_pending: false,
            status_y: 0,
            list_visible: false,
        };
        if let Some(message) = warning {
            p.notes[Tab::Host as usize] = message.clone();
            p.notes[Tab::Containers as usize] = message;
        } else {
            p.refresh();
        }
        p.layout();
        p
    }
    pub fn resize(&mut self, w: i32, h: i32) {
        if (self.width, self.height) != (w, h) {
            self.width = w;
            self.height = h;
            self.kb = Keyboard::new(w, h, false);
            self.layout();
        }
    }
    pub fn keyboard(&mut self) -> Option<&mut Keyboard> {
        self.focus.map(|_| &mut self.kb)
    }
    /// Called when the screen locks or the input device loses its current contact.
    pub fn cancel_input(&mut self) {
        self.kb.cancel();
        self.list.start = None;
        self.list.pressed = None;
        self.confirm = false;
        self.layout();
    }
    fn launch(
        &mut self,
        tab: Tab,
        note: &str,
        work: impl FnOnce() -> Reply<Outcome> + Send + 'static,
    ) {
        let i = tab as usize;
        if self.pending[i].is_some() {
            return;
        }
        let (tx, rx) = mpsc::channel();
        self.notes[i] = note.into();
        self.pending[i] = Some(rx);
        std::thread::spawn(move || {
            let _ = tx.send(work());
        });
    }
    fn refresh(&mut self) {
        let cfg = self.cfg.clone();
        let api = self.runtime.clone();
        self.launch(Tab::Containers, "Containers ophalen…", move || {
            api.list(&cfg).map(Outcome::Containers)
        });
    }
    fn row(&mut self, y: &mut i32, h: i32, controls: &[(Control, &str)]) {
        let n = controls.len() as i32;
        for (i, (control, label)) in controls.iter().enumerate() {
            let x = self.width * i as i32 / n;
            let width = self.width * (i as i32 + 1) / n - x;
            let r = rect(x + 4, *y + 3, (width - 8).max(1), h - 6);
            if let Control::Edit(f) = control {
                self.fields[*f as usize].rect = r;
                self.visible_fields.push(*f);
            }
            let color = if *control == Control::Tab(self.tab) {
                w::PANEL_HI
            } else {
                w::PANEL
            };
            self.buttons
                .push((*control, Button::new(r, *label).color(color)));
        }
        *y += h;
    }
    fn layout(&mut self) {
        self.buttons.clear();
        self.visible_fields.clear();
        self.list_visible = false;
        let mut y = BAR_H;
        let mut h = ((self.height - BAR_H) / 10).clamp(48, 78);
        if self.focus.is_some() {
            h = h.min(((self.kb.top() - BAR_H - 18) / 3).max(0));
        }
        self.row(
            &mut y,
            h,
            &[
                (Control::Tab(Tab::Containers), "Containers"),
                (Control::Tab(Tab::Hub), "Docker Hub"),
                (Control::Tab(Tab::Host), "Host"),
            ],
        );
        if let Some(f) = self.focus {
            self.row(&mut y, h + 18, &[(Control::Edit(f), "")]);
            if f == Field::Query {
                self.row(
                    &mut y,
                    h,
                    &[(Control::Search, "Zoeken"), (Control::Done, "Sluiten")],
                );
            } else {
                self.row(&mut y, h, &[(Control::Done, "Klaar")]);
            }
        } else {
            match self.tab {
                Tab::Containers => {
                    if self.selected.is_none() {
                        self.row(&mut y, h, &[(Control::Refresh, "Vernieuwen")]);
                    } else if self.logs.is_some() {
                        self.row(&mut y, h, &[(Control::Close, "Logs sluiten")]);
                    } else if self.confirm {
                        self.row(
                            &mut y,
                            h,
                            &[
                                (Control::Confirm, "Ja, verwijder"),
                                (Control::Close, "Annuleren"),
                            ],
                        );
                    } else {
                        self.row(
                            &mut y,
                            h,
                            &[
                                (Control::Action(ContainerAction::Start), "Start"),
                                (Control::Action(ContainerAction::Stop), "Stop"),
                                (Control::Action(ContainerAction::Restart), "Herstart"),
                            ],
                        );
                        self.row(
                            &mut y,
                            h,
                            &[
                                (Control::Logs, "Logs"),
                                (Control::Action(ContainerAction::Remove), "Verwijder"),
                                (Control::Close, "Sluiten"),
                            ],
                        );
                    }
                    self.list_visible = self.selected.is_none() || self.logs.is_some();
                }
                Tab::Hub if self.repo.is_none() => {
                    self.row(
                        &mut y,
                        h + 18,
                        &[
                            (Control::Edit(Field::Query), ""),
                            (Control::Search, "Zoeken"),
                        ],
                    );
                    self.list_visible = true;
                }
                Tab::Hub if self.tag.is_none() => {
                    self.row(&mut y, h, &[(Control::Back, "Naar zoekresultaten")]);
                    self.list_visible = true;
                }
                Tab::Hub => {
                    self.row(&mut y, h, &[(Control::Back, "Andere tag kiezen")]);
                    self.row(&mut y, h + 18, &[(Control::Edit(Field::Name), "")]);
                    self.row(&mut y, h + 18, &[(Control::Edit(Field::Port), "")]);
                    let label = format!("Herstartbeleid: {}", POLICIES[self.policy]);
                    self.row(&mut y, h, &[(Control::Policy, &label)]);
                    self.row(&mut y, h, &[(Control::Install, "Installeren")]);
                }
                Tab::Host => {
                    let mode = if self.draft.mode == DockerMode::Local {
                        "Lokaal"
                    } else {
                        "Op afstand (SSH)"
                    };
                    self.row(&mut y, h, &[(Control::Mode, &format!("Host: {mode}"))]);
                    if self.draft.mode == DockerMode::RemoteSsh {
                        self.row(&mut y, h + 18, &[(Control::Edit(Field::Target), "")]);
                        self.row(&mut y, h + 18, &[(Control::Edit(Field::SshPort), "")]);
                    }
                    self.row(
                        &mut y,
                        h,
                        &[(
                            Control::Arch,
                            &format!("Architectuur: {}", self.draft.preferred_arch),
                        )],
                    );
                    self.row(
                        &mut y,
                        h,
                        &[
                            (Control::Test, "Test verbinding"),
                            (Control::Save, "Opslaan"),
                        ],
                    );
                }
            }
        }
        self.status_y = y + 6;
        y += if self.list_visible {
            ((self.height - y) / 3).clamp(48, 108)
        } else {
            0
        };
        self.list.rect = rect(4, y, (self.width - 8).max(1), (self.height - y).max(0));
        self.list.start = None;
        self.list.pressed = None;
        let items = if !self.list_visible {
            vec![]
        } else {
            self.items()
        };
        self.list.set_items(items);
    }
    fn items(&self) -> Vec<Item> {
        match self.tab {
            Tab::Containers => {
                if let Some(logs) = &self.logs {
                    logs.iter()
                        .map(|s| Item {
                            text: s.clone(),
                            sub: String::new(),
                            color: w::FG,
                        })
                        .collect()
                } else {
                    self.containers
                        .iter()
                        .map(|c| Item {
                            text: c.name.clone(),
                            sub: format!("{}  ·  {}", c.image, c.status),
                            color: if c.state == "running" {
                                w::GREEN
                            } else {
                                w::DIM
                            },
                        })
                        .collect()
                }
            }
            Tab::Hub if self.repo.is_none() => self
                .repos
                .iter()
                .map(|r| Item {
                    text: format!(
                        "{}{}  ·  {} sterren",
                        r.name,
                        if r.is_official { " [officieel]" } else { "" },
                        r.star_count
                    ),
                    sub: r.description.clone(),
                    color: w::FG,
                })
                .collect(),
            Tab::Hub => self
                .tags
                .iter()
                .map(|t| Item {
                    text: t.name.clone(),
                    sub: t.architectures.join(", "),
                    color: w::FG,
                })
                .collect(),
            Tab::Host => vec![],
        }
    }
    fn status(&self) -> String {
        let mut parts = vec![];
        if self.tab == Tab::Containers {
            if let Some(c) = &self.selected {
                parts.push(if self.confirm {
                    format!("{} verwijderen?", c.name)
                } else {
                    format!("{}  ·  {}", c.name, c.image)
                });
            }
        } else if self.tab == Tab::Hub {
            if let Some(repo) = &self.repo {
                parts.push(if let Some(tag) = &self.tag {
                    format!("Installeer {repo}:{tag} op {}.", self.host_label())
                } else {
                    format!("Kies een tag voor {repo} ({}).", self.cfg.preferred_arch)
                });
            }
        }
        parts.push(self.notes[self.tab as usize].clone());
        if self.tab == Tab::Host {
            parts.push(if self.draft.mode == DockerMode::Local {
                "Op de I14 met kernel 3.18 werkt containerbeheer via SSH. Op Linux 7 kan een lokale Docker- of Podman-dienst containers draaien. Docker Hub werkt in beide modi.".into()
            } else {
                "SSH gebruikt de sleutel en bekende hosts van dit apparaat.".into()
            });
        }
        parts.join(" ")
    }
    fn host_label(&self) -> &str {
        if self.cfg.mode == DockerMode::Local {
            "dit apparaat"
        } else {
            &self.cfg.ssh_target
        }
    }
    pub fn draw(&mut self, c: &mut Canvas, mid: &Font, small: &Font) {
        for (control, b) in &self.buttons {
            if !matches!(control, Control::Edit(_)) {
                b.draw(c, small);
            }
        }
        for &field in &self.visible_fields {
            self.fields[field as usize].draw(c, mid, small);
        }
        let bottom = if self.focus.is_some() {
            self.kb.top()
        } else if self.list_visible {
            self.list.rect.y
        } else {
            self.height
        };
        let mut y = self.status_y;
        let cols = ((self.width - 20) / (small.w as i32).max(1)).max(1) as usize;
        let status = self.status();
        let mut rest = status.trim();
        while !rest.is_empty() && y + small.h as i32 <= bottom {
            let limit = rest.char_indices().nth(cols).map_or(rest.len(), |(i, _)| i);
            let split = if limit < rest.len() && !rest[limit..].starts_with(char::is_whitespace) {
                rest[..limit].rfind(char::is_whitespace).unwrap_or(limit)
            } else {
                limit
            };
            c.text(
                10,
                y,
                &rest[..split],
                small,
                w::FG,
                w::BG,
                1,
                Some(self.width - 20),
            );
            rest = rest[split..].trim_start();
            y += small.h as i32 + 3;
        }
        if self.list_visible {
            self.list.draw(c, mid, small);
        }
        if self.focus.is_some() {
            self.kb.draw(c, mid);
        }
    }
    fn config_from_fields(&self) -> Reply<DockerConfig> {
        let mut cfg = self.draft.clone();
        if cfg.mode == DockerMode::Local {
            // The hidden SSH fields may contain an unfinished edit.
            cfg.ssh_target = self.cfg.ssh_target.clone();
            cfg.ssh_port = self.cfg.ssh_port;
            return Ok(cfg);
        }
        cfg.ssh_target = self.fields[Field::Target as usize].value.clone();
        cfg.ssh_port = port(&self.fields[Field::SshPort as usize].value)
            .ok_or("Ongeldige SSH-poort (1–65535).")?;
        cfg.validate()?;
        Ok(cfg)
    }
    fn activate(&mut self, control: Control) -> Reply<()> {
        if let Control::Tab(tab) = control {
            if tab == self.tab {
                return Ok(());
            }
            self.tab = tab;
            self.focus = None;
            self.confirm = false;
            self.list.offset = 0;
            if tab == Tab::Containers && self.selected.is_none() {
                self.refresh();
            }
            return Ok(());
        }
        if self.pending[self.tab as usize].is_some() {
            return Ok(());
        }
        match control {
            Control::Tab(_) => unreachable!(),
            Control::Edit(field) => {
                self.focus = Some(field);
            }
            Control::Done => self.focus = None,
            Control::Refresh => self.refresh(),
            Control::Search => {
                let query = self.fields[Field::Query as usize].value.trim().to_string();
                if query.is_empty() {
                    return Err("Vul een zoekterm in.".into());
                }
                self.focus = None;
                self.repos.clear();
                self.list.offset = 0;
                let api = self.hub.clone();
                self.launch(Tab::Hub, "Docker Hub doorzoeken…", move || {
                    api.search(&query).map(Outcome::Repos)
                });
            }
            Control::Back => {
                if self.tag.take().is_none() {
                    self.repo = None;
                }
                self.notes[Tab::Hub as usize].clear();
                self.list.offset = 0;
            }
            Control::Policy => self.policy = (self.policy + 1) % POLICIES.len(),
            Control::Install => {
                let spec = InstallSpec {
                    image: self.repo.clone().ok_or("Kies een repository.")?,
                    tag: self.tag.clone().ok_or("Kies een tag.")?,
                    container_name: self.fields[Field::Name as usize].value.clone(),
                    ports: nonempty(&self.fields[Field::Port as usize].value),
                    env: vec![],
                    restart_policy: POLICIES[self.policy].into(),
                };
                build_docker_run_args(&spec)?;
                let api = self.runtime.clone();
                let cfg = self.cfg.clone();
                self.launch(
                    Tab::Hub,
                    "Image ophalen en container starten…",
                    move || api.install(&cfg, &spec).map(Outcome::Changed),
                );
            }
            Control::Mode => {
                self.draft.mode = match self.draft.mode {
                    DockerMode::Local => DockerMode::RemoteSsh,
                    DockerMode::RemoteSsh => DockerMode::Local,
                };
                self.notes[2].clear();
            }
            Control::Arch => {
                let pos = ARCHES
                    .iter()
                    .position(|&s| s == self.draft.preferred_arch)
                    .unwrap_or(0);
                self.draft.preferred_arch = ARCHES[(pos + 1) % ARCHES.len()].into();
                self.notes[2].clear();
            }
            Control::Test => {
                let api = self.runtime.clone();
                let cfg = self.config_from_fields()?;
                self.launch(Tab::Host, "Verbinding testen…", move || {
                    api.probe(&cfg).map(Outcome::Tested)
                });
            }
            Control::Save => {
                if self.pending.iter().any(Option::is_some) {
                    return Err("Wacht tot de lopende opdracht klaar is.".into());
                }
                let cfg = self.config_from_fields()?;
                cfg.save(&self.path)
                    .map_err(|e| format!("Opslaan mislukt. {e}"))?;
                self.cfg = cfg;
                self.containers.clear();
                self.selected = None;
                self.logs = None;
                self.repo = None;
                self.tag = None;
                self.notes[2] = "Hostinstellingen opgeslagen.".into();
                self.notes[1].clear();
            }
            Control::Close => {
                if self.confirm {
                    self.confirm = false;
                } else if self.logs.take().is_none() {
                    self.selected = None;
                }
            }
            Control::Action(ContainerAction::Remove) => self.confirm = true,
            Control::Confirm | Control::Action(_) => {
                let act = match control {
                    Control::Confirm if self.confirm => ContainerAction::Remove,
                    Control::Action(a) => a,
                    _ => return Ok(()),
                };
                self.confirm = false;
                let id = self
                    .selected
                    .as_ref()
                    .ok_or("Kies een container.")?
                    .id
                    .clone();
                let api = self.runtime.clone();
                let cfg = self.cfg.clone();
                self.launch(Tab::Containers, "Opdracht uitvoeren…", move || {
                    api.action(&cfg, &id, act).map(Outcome::Changed)
                });
            }
            Control::Logs => {
                let id = self
                    .selected
                    .as_ref()
                    .ok_or("Kies een container.")?
                    .id
                    .clone();
                let api = self.runtime.clone();
                let cfg = self.cfg.clone();
                self.launch(Tab::Containers, "Logs ophalen…", move || {
                    api.logs(&cfg, &id, 200).map(Outcome::Logs)
                });
            }
        }
        Ok(())
    }
    fn choose(&mut self, index: usize) {
        if self.pending[self.tab as usize].is_some()
            || (self.tab == Tab::Containers && self.logs.is_some())
        {
            return;
        }
        match self.tab {
            Tab::Containers if self.logs.is_none() => {
                self.selected = self.containers.get(index).cloned();
                self.confirm = false;
            }
            Tab::Hub if self.repo.is_none() => {
                if let Some(r) = self.repos.get(index) {
                    let repo = r.name.clone();
                    let api = self.hub.clone();
                    self.launch(Tab::Hub, "Tags ophalen…", move || {
                        api.tags(&repo).map(|tags| Outcome::Tags(repo, tags))
                    });
                }
            }
            Tab::Hub => {
                if let Some(t) = self.tags.get(index) {
                    self.tag = Some(t.name.clone());
                }
            }
            _ => {}
        }
        self.list.offset = 0;
        self.layout();
    }
    fn click(&mut self, control: Control) {
        if let Err(e) = self.activate(control) {
            self.notes[self.tab as usize] = e;
        }
        self.layout();
    }
    pub fn touch(&mut self, ev: Gesture, now: f64) -> bool {
        if self.focus.is_some() {
            let (used, key) = self.kb.touch(ev, crate::app::instant(now));
            if let Some(k) = key {
                self.key(k);
            }
            if used {
                return true;
            }
        }
        self.touch_controls(ev)
    }

    pub(crate) fn touch_controls(&mut self, ev: Gesture) -> bool {
        for (control, b) in &mut self.buttons {
            let (used, clicked) = b.touch(ev);
            if clicked {
                let control = *control;
                self.click(control);
                return true;
            }
            if used {
                return true;
            }
        }
        if self.list_visible {
            let (used, row) = self.list.touch(ev);
            if let Some(i) = row {
                self.choose(i);
            }
            return used;
        }
        false
    }
    pub fn key(&mut self, k: Key) {
        if let Some(f) = self.focus {
            match k.name {
                KeyName::Named("enter") if f == Field::Query => self.click(Control::Search),
                KeyName::Named("enter" | "esc") => self.click(Control::Done),
                _ => {
                    self.fields[f as usize].key(k);
                }
            }
        }
    }
    fn apply(&mut self, tab: Tab, result: Reply<Outcome>) {
        let note = match result {
            Ok(Outcome::Containers(rows)) => {
                self.containers = rows;
                if self.containers.is_empty() {
                    "Geen containers op deze host.".into()
                } else {
                    format!("Containers op {}.", self.host_label())
                }
            }
            Ok(Outcome::Repos(repos)) => {
                self.repos = repos;
                if self.repos.is_empty() {
                    "Geen repositories gevonden.".into()
                } else {
                    "Kies een repository.".into()
                }
            }
            Ok(Outcome::Tags(repo, tags)) => {
                self.repo = Some(repo);
                self.tag = None;
                self.fields[Field::Name as usize].value.clear();
                self.fields[Field::Port as usize].value.clear();
                self.policy = 0;
                self.tags = tags
                    .into_iter()
                    .filter(|t| {
                        self.cfg.preferred_arch == "alle"
                            || t.architectures.contains(&self.cfg.preferred_arch)
                    })
                    .collect();
                if self.tags.is_empty() {
                    "Geen passende tags. Wijzig het architectuurfilter bij Host.".into()
                } else {
                    String::new()
                }
            }
            Ok(Outcome::Logs(logs)) => {
                self.logs = Some(logs);
                self.list.offset = 0;
                String::new()
            }
            Ok(Outcome::Changed(msg)) => {
                self.selected = None;
                self.logs = None;
                self.confirm = false;
                self.containers.clear();
                if tab == Tab::Hub {
                    self.repo = None;
                    self.tag = None;
                    if self.tab == Tab::Hub {
                        self.tab = Tab::Containers;
                    }
                }
                if self.pending[Tab::Containers as usize].is_some() {
                    self.refresh_after_pending = true;
                } else {
                    self.refresh();
                }
                msg
            }
            Ok(Outcome::Tested(msg)) => msg,
            Err(e) => {
                if tab == Tab::Containers && self.selected.is_none() {
                    self.containers.clear();
                }
                e
            }
        };
        self.notes[tab as usize] = note;
        if tab == self.tab || self.tab == Tab::Containers {
            self.layout();
        }
    }
    pub fn tick(&mut self, now: f64) -> bool {
        let mut dirty = false;
        for tab in [Tab::Containers, Tab::Hub, Tab::Host] {
            let slot = &mut self.pending[tab as usize];
            if let Some(rx) = slot {
                let result = match rx.try_recv() {
                    Ok(result) => result,
                    Err(mpsc::TryRecvError::Empty) => continue,
                    Err(mpsc::TryRecvError::Disconnected) => {
                        Err("De achtergrondtaak is gestopt.".into())
                    }
                };
                *slot = None;
                self.apply(tab, result);
                if tab == Tab::Containers
                    && self.refresh_after_pending
                    && self.pending[tab as usize].is_none()
                {
                    self.refresh_after_pending = false;
                    self.refresh();
                }
                dirty = true;
            }
        }
        if self.focus.is_some() {
            if let Some(k) = self.kb.tick(crate::app::instant(now)) {
                self.key(k);
                dirty = true;
            }
        }
        dirty
    }
}
fn nonempty(value: &str) -> Vec<String> {
    if value.is_empty() {
        vec![]
    } else {
        vec![value.to_owned()]
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use std::sync::Mutex;
    use std::time::Instant;

    const ID: &str = "abcdef123456";
    const SEARCH: &str = r#"{"results":[{"repo_name":"nginx","short_description":"Webserver","star_count":14,"is_official":true,"pull_count":5000000000},{"repo_name":"team/site","is_official":false}]}"#;
    const TAGS: &str = r#"{"results":[{"name":"intel","images":[{"architecture":"amd64"}]},{"name":"stable","full_size":5642,"last_updated":"2026-11-05","images":[{"architecture":"amd64"},{"architecture":"arm64"},{"architecture":"arm64"}]}]}"#;
    const PS: &str = r#"{"ID":"abcdef123456","Names":"site","Image":"nginx:stable","Status":"Up","State":"running","Ports":"8080->80/tcp"}"#;
    fn spec() -> InstallSpec {
        InstallSpec {
            image: "nginx".into(),
            tag: "stable".into(),
            container_name: "site".into(),
            ports: vec!["8080:80".into()],
            env: vec![],
            restart_policy: "unless-stopped".into(),
        }
    }
    fn path(label: &str) -> PathBuf {
        static SERIAL: AtomicU64 = AtomicU64::new(0);
        std::env::temp_dir().join(format!(
            "i14-docker-{label}-{}-{}.json",
            std::process::id(),
            SERIAL.fetch_add(1, Ordering::Relaxed)
        ))
    }
    #[test]
    fn hub_parsers_handle_official_and_user_repos_and_multiarch_manifests() {
        let repos = parse_hub_search_json(SEARCH).unwrap();
        assert_eq!(repos.len(), 2);
        assert!(repos[0].is_official);
        assert_eq!(repos[0].description, "Webserver");
        assert_eq!(repos[0].star_count, 14);
        assert_eq!(repos[0].pull_count, 5_000_000_000);
        assert!(!repos[1].is_official);
        assert_eq!(qualified_repo(&repos[0].name), "library/nginx");
        assert_eq!(qualified_repo(&repos[1].name), "team/site");
        let tags = parse_hub_tags_json(TAGS).unwrap();
        assert_eq!(tags[0].full_size, None);
        assert_eq!(tags[1].name, "stable");
        assert_eq!(tags[1].architectures, ["amd64", "arm64"]);
        assert_eq!(tags[1].full_size, Some(5642));
        assert_eq!(tags[1].last_updated, "2026-11-05");
        for bad in ["{", "[]", "42", "null", "{}", r#"{"results":{}}"#] {
            assert!(parse_hub_tags_json(bad).is_err());
            assert!(parse_hub_search_json(bad).is_err());
        }
    }
    #[test]
    fn ps_skips_corrupt_lines_and_preserves_fields() {
        let output = format!(
            "{PS}\nbad\n{{}}\n{}\n",
            PS.replace(ID, "123456abcdef").replace("running", "exited")
        );
        let rows = parse_docker_ps_jsonl(&output);
        assert_eq!(rows.len(), 2);
        assert_eq!(
            rows[0],
            ContainerInfo {
                id: ID.into(),
                name: "site".into(),
                image: "nginx:stable".into(),
                status: "Up".into(),
                state: "running".into(),
                ports: "8080->80/tcp".into()
            }
        );
        assert_eq!(rows[1].state, "exited");
    }
    #[test]
    fn validates_command_boundaries() {
        for bad in [
            "; rm -rf /",
            "$(id)",
            "-oProxyCommand=cmd",
            "../",
            "a b",
            "a\nb",
            "\0",
            "",
        ] {
            for check in [
                validate_image_name,
                validate_tag,
                validate_container_name,
                validate_container_id,
                validate_port_spec,
                validate_env_var,
                validate_ssh_target,
            ] {
                assert!(!check(bad), "{bad:?}");
            }
        }
        for bad in [
            "a//b", "a..b", "img:tag", "../img", "IMG", "x/y/z", "alpine.", "x._y",
        ] {
            assert!(!validate_image_name(bad));
        }
        for good in ["alpine", "team/img__name", "a---b", "a.b", "a_2"] {
            assert!(validate_image_name(good));
        }
        assert!(validate_tag("_RC-1.2"));
        assert!(!validate_tag(&"x".repeat(129)));
        assert!(validate_container_name("Alpine_2.test"));
        assert!(!validate_container_id("gggggg123456"));
        assert!(!validate_container_id("a"));
        assert!(validate_container_id(&"1".repeat(64)));
        for p in [
            "8080:80",
            "8080:80/udp",
            "127.0.0.1:8080:80",
            "127.0.0.1:65535:1/tcp",
        ] {
            assert!(validate_port_spec(p));
        }
        for p in [
            "80",
            "0:80",
            "80:65536",
            "999.1.2.3:80:80",
            "*:80:80",
            "80:80/icmp",
            "80:+5",
            "80:80/udp/tcp",
        ] {
            assert!(!validate_port_spec(p));
        }
        for good in ["A=", "_FOO1=hello world", "TZ=Europe/Amsterdam", "X=a=b"] {
            assert!(validate_env_var(good));
        }
        for bad in [
            "9X=yes",
            "=value",
            "A=X\r",
            "A=X\n",
            "A=X\0",
            "A=$(id)",
            "A=; rm -rf /",
            "A=hello|foo",
        ] {
            assert!(!validate_env_var(bad));
        }
        for good in ["server", "user@192.168.1.10", "build-agent@host.local"] {
            assert!(validate_ssh_target(good));
        }
        for bad in [
            "user@-opt",
            "@host",
            "a@b@c",
            "host:22",
            "x..y",
            "a@host;false",
            "a@b\n",
            "a@b/../c",
        ] {
            assert!(!validate_ssh_target(bad));
        }
        assert_eq!(url_encode("café &/?#"), "caf%C3%A9%20%26%2F%3F%23");
    }
    #[test]
    fn validates_before_running_and_quotes_each_remote_argument() {
        let mut s = spec();
        s.env.push("LABEL=web server".into());
        assert_eq!(
            build_docker_run_args(&s).unwrap(),
            [
                "run",
                "-d",
                "--name",
                "site",
                "-p",
                "8080:80",
                "-e",
                "LABEL=web server",
                "--restart",
                "unless-stopped",
                "nginx:stable"
            ]
        );
        s.container_name.clear();
        assert!(!build_docker_run_args(&s)
            .unwrap()
            .contains(&"--name".into()));
        let invalid_edits: [fn(&mut InstallSpec); 6] = [
            |s| s.image = "-bad".into(),
            |s| s.tag = "$(id)".into(),
            |s| s.container_name = ".bad".into(),
            |s| s.ports.push("80;".into()),
            |s| s.env.push("BAD=$X".into()),
            |s| s.restart_policy = "x".into(),
        ];
        for change in invalid_edits {
            let mut s = spec();
            change(&mut s);
            assert!(build_docker_run_args(&s).is_err());
        }
        let cfg = DockerConfig {
            mode: DockerMode::RemoteSsh,
            ssh_target: "user@host".into(),
            ssh_port: 2222,
            ..Default::default()
        };
        let cmd = command(
            &cfg,
            "docker",
            &["ps", "--format", "{{json .}}", "LABEL=web server"],
        )
        .unwrap();
        assert_eq!(cmd.get_program(), "ssh");
        assert_eq!(
            cmd.get_args()
                .map(|a| a.to_str().unwrap())
                .collect::<Vec<_>>(),
            [
                "-T",
                "-o",
                "BatchMode=yes",
                "-o",
                "ConnectTimeout=5",
                "-p",
                "2222",
                "--",
                "user@host",
                "env",
                "-u",
                "DOCKER_HOST",
                "-u",
                "DOCKER_CONTEXT",
                "docker",
                "--context",
                "default",
                "'ps'",
                "'--format'",
                "'{{json .}}'",
                "'LABEL=web server'"
            ]
        );
        assert!(CliContainerApi
            .action(&cfg, "bad", ContainerAction::Remove)
            .is_err());
        assert!(CliContainerApi.logs(&cfg, "bad", 10).is_err());
    }
    #[test]
    fn config_replaces_privately_and_preserves_last_valid_save() {
        use std::os::unix::fs::DirBuilderExt;
        let dir = path("private");
        fs::DirBuilder::new().mode(0o700).create(&dir).unwrap();
        let p = dir.join("docker.json");
        assert_eq!(DockerConfig::load(&p), DockerConfig::default());
        fs::write(&p, b"[bad").unwrap();
        fs::set_permissions(&p, fs::Permissions::from_mode(0o644)).unwrap();
        assert_eq!(DockerConfig::load(&p), DockerConfig::default());
        let cfg = DockerConfig {
            mode: DockerMode::RemoteSsh,
            ssh_target: "user@host".into(),
            ssh_port: 2222,
            preferred_arch: "alle".into(),
        };
        let previous = fs::File::open(&p).unwrap();
        cfg.save(&p).unwrap();
        assert_ne!(
            previous.metadata().unwrap().ino(),
            fs::metadata(&p).unwrap().ino()
        );
        assert_eq!(fs::read_dir(&dir).unwrap().count(), 1);
        assert_eq!(DockerConfig::load(&p), cfg);
        assert_eq!(
            fs::metadata(&p).unwrap().permissions().mode() & 0o777,
            0o600
        );
        let mut bad = cfg.clone();
        bad.ssh_target = "-X".into();
        assert!(bad.save(&p).is_err());
        assert_eq!(DockerConfig::load(&p), cfg);
        fs::write(
            &p,
            r#"{"mode":"remote_ssh","ssh_target":"-X","ssh_port":65536,"preferred_arch":false}"#,
        )
        .unwrap();
        assert!(DockerConfig::try_load(&p).is_err());
        for mode in [0o620, 0o602, 0o604] {
            cfg.save(&p).unwrap();
            fs::set_permissions(&p, fs::Permissions::from_mode(mode)).unwrap();
            let page = offline_page(400, 600, &p);
            assert_eq!(page.cfg.mode, DockerMode::Local);
            assert!(page.pending.iter().all(Option::is_none));
            assert!(page.status().contains("niet geladen"));
        }
        cfg.save(&p).unwrap();
        fs::OpenOptions::new()
            .append(true)
            .open(&p)
            .unwrap()
            .write_all(&vec![b' '; 16385])
            .unwrap();
        assert!(DockerConfig::try_load(&p).is_err());
        let link = dir.join("link");
        std::os::unix::fs::symlink(&p, &link).unwrap();
        assert!(DockerConfig::try_load(&link).is_err());
        assert!(DockerConfig::try_load(&dir).is_err());
        let fifo = dir.join("fifo");
        let c_path = std::ffi::CString::new(fifo.as_os_str().as_encoded_bytes()).unwrap();
        assert_eq!(unsafe { libc::mkfifo(c_path.as_ptr(), 0o600) }, 0);
        assert!(DockerConfig::try_load(&fifo).is_err());
        fs::remove_dir_all(dir).unwrap();
    }

    pub(crate) fn offline_page(w: i32, h: i32, path: &Path) -> DockerPage {
        DockerPage::new(w, h, path, Box::new(Hub), Box::<Runtime>::default())
    }

    struct Hub;
    impl DockerHubApi for Hub {
        fn search(&self, q: &str) -> Reply<Vec<HubRepo>> {
            assert_eq!(q, "web");
            parse_hub_search_json(SEARCH)
        }
        fn tags(&self, r: &str) -> Reply<Vec<HubTag>> {
            assert_eq!(r, "nginx");
            parse_hub_tags_json(TAGS)
        }
    }
    #[derive(Default)]
    struct Runtime {
        containers: Mutex<Vec<ContainerInfo>>,
    }
    impl ContainerApi for Runtime {
        fn probe(&self, cfg: &DockerConfig) -> Reply<String> {
            assert_eq!(cfg.mode, DockerMode::RemoteSsh);
            assert_eq!(cfg.ssh_target, "user@server");
            Ok("Verbonden".into())
        }
        fn list(&self, _: &DockerConfig) -> Reply<Vec<ContainerInfo>> {
            Ok(self.containers.lock().unwrap().clone())
        }
        fn install(&self, _: &DockerConfig, s: &InstallSpec) -> Reply<String> {
            assert_eq!(
                s,
                &InstallSpec {
                    restart_policy: "no".into(),
                    ..spec()
                }
            );
            *self.containers.lock().unwrap() = parse_docker_ps_jsonl(PS);
            Ok("Geïnstalleerd".into())
        }
        fn action(&self, _: &DockerConfig, id: &str, act: ContainerAction) -> Reply<String> {
            let mut rows = self.containers.lock().unwrap();
            assert_eq!(id, rows[0].id);
            match act {
                ContainerAction::Remove => rows.clear(),
                ContainerAction::Stop => rows[0].state = "exited".into(),
                ContainerAction::Start | ContainerAction::Restart => {
                    rows[0].state = "running".into()
                }
            }
            Ok("Klaar".into())
        }
        fn logs(&self, _: &DockerConfig, id: &str, tail: usize) -> Reply<Vec<String>> {
            assert_eq!(id, ID);
            Ok((0..tail).map(|n| format!("regel {n}")).collect())
        }
    }
    fn idle(p: &mut DockerPage) {
        let deadline = Instant::now() + Duration::from_secs(3);
        while p.pending.iter().any(Option::is_some) {
            assert!(Instant::now() < deadline);
            p.tick(1.);
            std::thread::yield_now();
        }
    }
    fn tap(p: &mut DockerPage, x: i32, y: i32) {
        assert!(p.touch(Gesture::Down(x, y), 1.));
        assert!(p.touch(Gesture::Up(x, y), 1.));
    }
    fn press(p: &mut DockerPage, id: Control) {
        let r = p
            .buttons
            .iter()
            .find(|(a, _)| *a == id)
            .expect("zichtbare knop")
            .1
            .rect;
        tap(p, r.x + r.w / 2, r.y + r.h / 2);
    }
    fn first(p: &mut DockerPage) {
        let r = p.list.rect;
        tap(p, r.x + 20, r.y + 20);
    }
    fn type_text(p: &mut DockerPage, f: Field, text: &str) {
        press(p, Control::Edit(f));
        assert!(p.keyboard().is_some());
        for c in text.chars() {
            p.key(Key::plain(KeyName::Char(c)));
        }
        p.key(Key::plain(KeyName::Named("enter")));
        assert!(p.keyboard().is_none());
    }
    #[test]
    fn editing_controls_fit_above_keyboard_after_resize() {
        let mut p = offline_page(720, 1280, &path("layout"));
        for field in [
            Field::Query,
            Field::Target,
            Field::SshPort,
            Field::Port,
            Field::Name,
        ] {
            p.focus = Some(field);
            for (w, h) in [(400, 600), (1600, 720)] {
                p.resize(w, h);
                let top = p.keyboard().unwrap().top();
                assert!(p
                    .buttons
                    .iter()
                    .all(|(_, b)| b.rect.h > 0 && b.rect.y + b.rect.h <= top));
                assert!(p.visible_fields.contains(&field));
            }
        }
    }

    #[test]
    fn offline_container_host_leaves_hub_and_keyboard_available() {
        let mut p = DockerPage::new(
            720,
            1280,
            path("offline"),
            Box::new(Hub),
            Box::<Runtime>::default(),
        );
        idle(&mut p);
        // Keep a container request in flight until after the Hub responds.
        let (tx, rx) = mpsc::channel();
        p.pending[Tab::Containers as usize] = Some(rx);
        press(&mut p, Control::Tab(Tab::Hub));
        press(&mut p, Control::Edit(Field::Query));
        let font = Font::parse(&crate::font::tests::tiny()).unwrap();
        let mut canvas = Canvas::new(720, 1280, None);
        p.draw(&mut canvas, &font, &font);
        for key in ["w", "e", "b", "enter"] {
            let r = p
                .keyboard()
                .unwrap()
                .keys
                .iter()
                .find(|k| k.out == key)
                .unwrap()
                .hit;
            tap(&mut p, r.x + r.w / 2, r.y + r.h / 2);
        }
        let deadline = Instant::now() + Duration::from_secs(3);
        while p.pending[Tab::Hub as usize].is_some() {
            assert!(Instant::now() < deadline);
            p.tick(1.);
            std::thread::yield_now();
        }
        assert!(p.keyboard().is_none());
        assert_eq!(p.repos.len(), 2);
        tx.send(Err(STOCK.into())).unwrap();
        p.tick(2.);
        assert_eq!(p.tab, Tab::Hub);
        assert!(!p.status().contains("3.18"));
        assert!(p.notes[Tab::Containers as usize].contains("3.18"));
        p.draw(&mut canvas, &font, &font);
        assert_eq!(canvas.pixel(0, 0), [0, 0, 0]);
    }

    #[test]
    fn browse_install_manage_and_save_a_remote_host_using_touch() {
        let path = path("flow");
        let mut p = DockerPage::new(720, 1280, &path, Box::new(Hub), Box::<Runtime>::default());
        idle(&mut p);
        p.resize(620, 1080);
        press(&mut p, Control::Tab(Tab::Hub));
        type_text(&mut p, Field::Query, "web");
        idle(&mut p);
        assert_eq!(p.list.items.len(), 2);
        assert!(p.list.items[0].text.contains("[officieel]"));
        first(&mut p);
        idle(&mut p);
        assert_eq!(p.list.items.len(), 1);
        assert_eq!(p.list.items[0].text, "stable");
        first(&mut p);
        type_text(&mut p, Field::Name, "site");
        type_text(&mut p, Field::Port, "8080:80");
        press(&mut p, Control::Policy);
        press(&mut p, Control::Install);
        idle(&mut p);
        assert_eq!(p.tab, Tab::Containers);
        assert_eq!(p.list.items[0].color, w::GREEN);
        first(&mut p);
        press(&mut p, Control::Action(ContainerAction::Stop));
        idle(&mut p);
        assert_eq!(p.list.items[0].color, w::DIM);
        first(&mut p);
        press(&mut p, Control::Action(ContainerAction::Start));
        idle(&mut p);
        assert_eq!(p.list.items[0].color, w::GREEN);
        first(&mut p);
        press(&mut p, Control::Logs);
        idle(&mut p);
        assert_eq!(p.list.items[0].text, "regel 0");
        let y = p.list.rect.y + 200;
        p.touch(Gesture::Down(100, y), 2.);
        p.touch(Gesture::Move(100, y - 150), 2.);
        p.touch(Gesture::Up(100, y - 150), 2.);
        assert!(p.list.offset > 0);
        press(&mut p, Control::Close);
        press(&mut p, Control::Action(ContainerAction::Remove));
        press(&mut p, Control::Close);
        assert_eq!(p.containers.len(), 1);
        assert!(!p.confirm);
        press(&mut p, Control::Action(ContainerAction::Remove));
        press(&mut p, Control::Confirm);
        idle(&mut p);
        assert!(p.list.items.is_empty());
        press(&mut p, Control::Tab(Tab::Host));
        assert!(p.status().contains("3.18"));
        press(&mut p, Control::Mode);
        press(&mut p, Control::Save);
        assert!(!path.exists());
        type_text(&mut p, Field::Target, "user@server");
        press(&mut p, Control::Arch);
        press(&mut p, Control::Test);
        idle(&mut p);
        assert!(p.status().contains("Verbonden"));
        press(&mut p, Control::Save);
        let cfg = DockerConfig::load(&path);
        assert_eq!(cfg.mode, DockerMode::RemoteSsh);
        assert_eq!(cfg.ssh_target, "user@server");
        assert_eq!(cfg.preferred_arch, "amd64");
        fs::remove_file(path).unwrap();
    }
}
