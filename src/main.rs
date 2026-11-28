//! mc-panel: local web panel that installs and runs Fabric Minecraft servers
//! with Geyser/Floodgate (Bedrock crossplay), ViaFabric and Modrinth mods.

use anyhow::{Context, Result, anyhow, bail};
use axum::{
    Json, Router,
    extract::{Path, Query, Request, State},
    http::{Method, StatusCode},
    middleware::{self, Next},
    response::{Html, IntoResponse, Response},
    routing::{get, post},
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{
    collections::{HashMap, HashSet, VecDeque},
    fs,
    path::{Path as FsPath, PathBuf},
    sync::Arc,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};
use tokio::{
    io::{AsyncBufReadExt, AsyncRead, AsyncWriteExt, BufReader},
    process::{ChildStdin, Command},
    sync::{Mutex, oneshot},
    time::sleep,
};

const UA: &str = "mc-panel/0.1 (local server manager)";
const LOG_CAP: usize = 5000;
const MANIFEST: &str = ".panel-managed.json";
// Aikar's G1 flags, minus options removed in newer JDKs.
const JVM_FLAGS: &[&str] = &[
    "-XX:+UseG1GC",
    "-XX:+ParallelRefProcEnabled",
    "-XX:MaxGCPauseMillis=200",
    "-XX:+UnlockExperimentalVMOptions",
    "-XX:+DisableExplicitGC",
    "-XX:+AlwaysPreTouch",
    "-XX:G1NewSizePercent=30",
    "-XX:G1MaxNewSizePercent=40",
    "-XX:G1HeapRegionSize=8M",
    "-XX:G1ReservePercent=20",
    "-XX:G1HeapWastePercent=5",
    "-XX:G1MixedGCCountTarget=4",
    "-XX:InitiatingHeapOccupancyPercent=15",
    "-XX:G1MixedGCLiveThresholdPercent=90",
    "-XX:SurvivorRatio=32",
    "-XX:+PerfDisableSharedMem",
    "-XX:MaxTenuringThreshold=1",
];

#[derive(Serialize, Deserialize, Clone, Default)]
#[serde(default)]
struct Cfg {
    name: String,
    mc_version: String,
    loader_version: String, // empty = latest stable
    memory_mb: u32,
    java: String, // empty = auto-pick by Minecraft version
    jvm_args: String,
    port: u16,
    bedrock_port: u16,
    mods: Vec<String>, // Modrinth slugs or ids; required deps resolve automatically
    installed: String, // signature of the last successful install
}

fn sig(c: &Cfg) -> String {
    format!("{}|{}|{}", c.mc_version, c.loader_version, c.mods.join(","))
}

struct Rt {
    status: &'static str, // stopped | installing | starting | running | stopping
    log: VecDeque<String>,
    total: usize,
    stdin: Option<ChildStdin>,
    kill: Option<oneshot::Sender<()>>,
    pid: Option<u32>,
    started: Option<Instant>,
    run: u64,
}

impl Rt {
    fn push(&mut self, line: impl Into<String>) {
        self.log.push_back(line.into());
        self.total += 1;
        if self.log.len() > LOG_CAP {
            self.log.pop_front();
        }
    }
    async fn send(&mut self, cmd: &str) -> Result<()> {
        let si = self
            .stdin
            .as_mut()
            .ok_or_else(|| anyhow!("server is not running"))?;
        si.write_all(format!("{}\n", cmd.replace(['\r', '\n'], " ")).as_bytes())
            .await?;
        Ok(si.flush().await?)
    }
}

type Shared = Arc<Mutex<Rt>>;

struct App {
    data: PathBuf,
    http: reqwest::Client,
    rts: Mutex<HashMap<String, Shared>>,
}

type S = State<Arc<App>>;

struct E(anyhow::Error);
impl IntoResponse for E {
    fn into_response(self) -> Response {
        (StatusCode::BAD_REQUEST, format!("{:#}", self.0)).into_response()
    }
}
impl<T: Into<anyhow::Error>> From<T> for E {
    fn from(e: T) -> Self {
        E(e.into())
    }
}
type R<T> = std::result::Result<T, E>;

// ---------- files ----------

fn safe_name(s: &str) -> bool {
    !s.is_empty() && !s.contains(['/', '\\']) && s != "." && s != ".."
}

fn read_props(p: &FsPath) -> Vec<(String, String)> {
    fs::read_to_string(p)
        .unwrap_or_default()
        .lines()
        .filter(|l| !l.starts_with('#'))
        .filter_map(|l| l.split_once('='))
        .map(|(k, v)| (k.trim().to_string(), v.to_string()))
        .collect()
}

fn write_props(p: &FsPath, changes: &HashMap<String, String>) -> Result<()> {
    let ok_key = |k: &str| {
        !k.is_empty()
            && k.bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"-_.".contains(&b))
    };
    let mut left: HashMap<&str, String> = changes
        .iter()
        .filter(|(k, _)| ok_key(k))
        .map(|(k, v)| (k.as_str(), v.replace(['\r', '\n'], "")))
        .collect();
    let mut out = String::new();
    for line in fs::read_to_string(p).unwrap_or_default().lines() {
        if !line.starts_with('#')
            && let Some((k, _)) = line.split_once('=')
            && let Some(v) = left.remove(k.trim())
        {
            out += &format!("{}={v}\n", k.trim());
            continue;
        }
        out += line;
        out.push('\n');
    }
    for (k, v) in left {
        out += &format!("{k}={v}\n");
    }
    Ok(fs::write(p, out)?)
}

/// Replace (or with `entry: None`, drop) the player `uuid` in whitelist.json / ops.json.
fn edit_list(p: &FsPath, uuid: &str, entry: Option<Value>) -> Result<()> {
    let mut v: Vec<Value> = fs::read_to_string(p)
        .ok()
        .and_then(|s| serde_json::from_str(&s).ok())
        .unwrap_or_default();
    v.retain(|e| e["uuid"] != uuid);
    v.extend(entry);
    Ok(fs::write(p, serde_json::to_string_pretty(&v)?)?)
}

fn read_list(p: &FsPath) -> Value {
    fs::read_to_string(p)
        .ok()
        .and_then(|s| serde_json::from_str(&s).ok())
        .unwrap_or(json!([]))
}

fn dashed(hex: &str) -> String {
    format!(
        "{}-{}-{}-{}-{}",
        &hex[..8],
        &hex[8..12],
        &hex[12..16],
        &hex[16..20],
        &hex[20..]
    )
}

/// (uuid, whitelist name) of a Bedrock player who tried to join, from Floodgate's log line.
/// Matching from the start of the message keeps chat text from posing as that line.
// ponytail: latest.log only, so a server restart forgets them until their next try.
fn seen_floodgate_player(log: &str, gamertag: &str) -> Option<(String, String)> {
    // Floodgate's name: prefix, underscores for spaces, cut to Java's 16 characters.
    let want: String = format!(".{}", gamertag.trim().replace(' ', "_"))
        .chars()
        .take(16)
        .collect();
    log.lines().rev().find_map(|line| {
        let msg = line.split_once("]: ")?.1;
        let mut w = msg
            .strip_prefix("Floodgate player who is logged in as ")?
            .split(' ');
        let (name, uuid) = (w.next()?, w.next()?);
        (name.eq_ignore_ascii_case(&want) && uuid.starts_with("00000000-0000-0000-"))
            .then(|| (uuid.to_string(), name.to_string()))
    })
}

/// Floodgate gives Bedrock players `UUID(0, xuid)`.
fn floodgate_uuid(xuid: u64) -> String {
    format!(
        "00000000-0000-0000-{:04x}-{:012x}",
        xuid >> 48,
        xuid & 0xffff_ffff_ffff
    )
}

fn now_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

// ---------- java / prism / host ----------

fn need_java(mc: &str) -> u32 {
    let p: Vec<u32> = mc
        .split(['.', '-'])
        .filter_map(|x| x.parse().ok())
        .collect();
    match p.as_slice() {
        [1, minor, rest @ ..] => {
            let patch = rest.first().copied().unwrap_or(0);
            if (*minor, patch) >= (20, 5) {
                21
            } else if *minor >= 18 {
                17
            } else if *minor == 17 {
                16
            } else {
                8
            }
        }
        _ => 25, // year-based versions (26.x+)
    }
}

fn home() -> PathBuf {
    PathBuf::from(std::env::var("HOME").unwrap_or_default())
}

fn prism_root() -> Option<PathBuf> {
    let h = home();
    [
        h.join(".local/share/PrismLauncher"),
        h.join(".var/app/org.prismlauncher.PrismLauncher/data/PrismLauncher"),
    ]
    .into_iter()
    .find(|p| p.is_dir())
}

/// Installed JVMs as (major, path to java binary).
fn javas() -> Vec<(u32, String)> {
    let mut roots = vec![PathBuf::from("/usr/lib/jvm")];
    if let Some(p) = prism_root() {
        roots.push(p.join("java"));
    }
    let mut out: Vec<(u32, String)> = roots
        .iter()
        .filter_map(|r| fs::read_dir(r).ok())
        .flatten()
        .flatten()
        .filter_map(|e| {
            let d = e.path();
            let bin = d.join("bin/java");
            let release = fs::read_to_string(d.join("release")).ok()?;
            let v = release
                .lines()
                .find_map(|l| l.strip_prefix("JAVA_VERSION="))?
                .trim_matches('"')
                .to_string();
            let mut it = v.split('.').filter_map(|x| x.parse::<u32>().ok());
            let major = match it.next()? {
                1 => it.next()?,
                m => m,
            };
            (bin.is_file() && !e.file_type().ok()?.is_symlink())
                .then(|| (major, bin.to_string_lossy().into_owned()))
        })
        .collect();
    out.sort();
    out.dedup();
    out
}

fn pick_java(mc: &str) -> Result<String> {
    let need = need_java(mc);
    javas()
        .into_iter()
        .find(|(m, _)| *m >= need)
        .map(|(_, p)| p)
        .ok_or_else(|| {
            anyhow!(
                "Minecraft {mc} needs Java {need}+. Install it: sudo pacman -S jdk{need}-openjdk"
            )
        })
}

fn prism_instances() -> Vec<Value> {
    let Some(root) = prism_root() else {
        return vec![];
    };
    let Ok(rd) = fs::read_dir(root.join("instances")) else {
        return vec![];
    };
    let mut out: Vec<Value> = rd
        .flatten()
        .filter_map(|e| {
            let d = e.path();
            let pack: Value =
                serde_json::from_str(&fs::read_to_string(d.join("mmc-pack.json")).ok()?).ok()?;
            let comps = pack["components"].as_array()?;
            let mc = comps.iter().find(|c| c["uid"] == "net.minecraft")?["version"]
                .as_str()?
                .to_string();
            let loader = comps
                .iter()
                .find_map(|c| match c["uid"].as_str()? {
                    "net.fabricmc.fabric-loader" => Some("fabric"),
                    "net.minecraftforge" => Some("forge"),
                    "net.neoforged" => Some("neoforge"),
                    "org.quiltmc.quilt-loader" => Some("quilt"),
                    _ => None,
                })
                .unwrap_or("vanilla");
            let id = e.file_name().to_string_lossy().into_owned();
            let name = fs::read_to_string(d.join("instance.cfg"))
                .ok()
                .and_then(|c| {
                    c.lines()
                        .find_map(|l| l.strip_prefix("name=").map(str::to_string))
                })
                .unwrap_or_else(|| id.clone());
            Some(json!({ "id": id, "name": name, "mc": mc, "loader": loader }))
        })
        .collect();
    out.sort_by(|a, b| a["id"].as_str().cmp(&b["id"].as_str()));
    out
}

fn lan_ip() -> String {
    // UDP connect sends no packet; it just picks the outbound interface.
    std::net::UdpSocket::bind("0.0.0.0:0")
        .and_then(|s| s.connect("192.0.2.1:9").map(|_| s))
        .and_then(|s| s.local_addr())
        .map(|a| a.ip().to_string())
        .unwrap_or_else(|_| "127.0.0.1".into())
}

fn rss_mb(pid: u32) -> Option<u64> {
    let s = fs::read_to_string(format!("/proc/{pid}/status")).ok()?;
    let kb: u64 = s
        .lines()
        .find_map(|l| l.strip_prefix("VmRSS:"))?
        .trim()
        .trim_end_matches(" kB")
        .trim()
        .parse()
        .ok()?;
    Some(kb / 1024)
}

// ---------- core ----------

impl App {
    fn dir(&self, id: &str) -> Result<PathBuf> {
        if id.is_empty()
            || !id
                .bytes()
                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
        {
            bail!("invalid server id");
        }
        Ok(self.data.join("servers").join(id))
    }

    fn load(&self, id: &str) -> Result<Cfg> {
        let p = self.dir(id)?.join("panel.json");
        Ok(serde_json::from_str(
            &fs::read_to_string(&p).with_context(|| format!("server '{id}' not found"))?,
        )?)
    }

    fn save(&self, id: &str, c: &Cfg) -> Result<()> {
        Ok(fs::write(
            self.dir(id)?.join("panel.json"),
            serde_json::to_string_pretty(c)?,
        )?)
    }

    fn ids(&self) -> Vec<String> {
        let mut v: Vec<String> = fs::read_dir(self.data.join("servers"))
            .into_iter()
            .flatten()
            .flatten()
            .filter(|e| e.path().join("panel.json").is_file())
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .collect();
        v.sort();
        v
    }

    async fn rt(&self, id: &str) -> Shared {
        self.rts
            .lock()
            .await
            .entry(id.to_string())
            .or_insert_with(|| {
                Arc::new(Mutex::new(Rt {
                    status: "stopped",
                    log: VecDeque::new(),
                    total: 0,
                    stdin: None,
                    kill: None,
                    pid: None,
                    started: None,
                    run: 0,
                }))
            })
            .clone()
    }

    async fn get_json(&self, url: &str) -> Result<Value> {
        Ok(self
            .http
            .get(url)
            .send()
            .await?
            .error_for_status()?
            .json()
            .await?)
    }

    async fn download(&self, url: &str, to: &FsPath) -> Result<()> {
        let bytes = self
            .http
            .get(url)
            .send()
            .await?
            .error_for_status()?
            .bytes()
            .await?;
        let tmp = to.with_extension("part");
        fs::write(&tmp, &bytes)?;
        Ok(fs::rename(tmp, to)?)
    }

    /// (uuid, whitelist name) for a Java name (Mojang) or a Bedrock gamertag (GeyserMC cache).
    async fn resolve_player(&self, name: &str, bedrock: bool) -> Result<(String, String)> {
        let name = name.trim();
        if bedrock {
            if name.is_empty()
                || name.len() > 20
                || !name.chars().all(|c| c.is_ascii_alphanumeric() || c == ' ')
            {
                bail!("'{name}' is not a valid gamertag");
            }
            let r = self
                .http
                .get(format!(
                    "https://api.geysermc.org/v2/xbox/xuid/{}",
                    name.replace(' ', "%20")
                ))
                .send()
                .await?;
            if !r.status().is_success() {
                bail!(
                    "GeyserMC does not know the gamertag '{name}' yet. Let them try to join once (they get kicked), then add them again."
                );
            }
            let xuid = r.json::<Value>().await?["xuid"]
                .as_u64()
                .ok_or_else(|| anyhow!("unexpected GeyserMC reply"))?;
            // Floodgate's default prefix and space handling; the server matches on the UUID anyway.
            return Ok((floodgate_uuid(xuid), format!(".{}", name.replace(' ', "_"))));
        }
        if name.is_empty()
            || name.len() > 25
            || !name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_')
        {
            bail!("'{name}' is not a valid Java name");
        }
        let r = self
            .http
            .get(format!(
                "https://api.mojang.com/users/profiles/minecraft/{name}"
            ))
            .send()
            .await?;
        if r.status() == StatusCode::NOT_FOUND {
            bail!("no Java account is named '{name}'. Bedrock player? Pick Bedrock.");
        }
        let v: Value = r.error_for_status()?.json().await?;
        let id = v["id"]
            .as_str()
            .filter(|s| s.len() == 32)
            .ok_or_else(|| anyhow!("unexpected Mojang reply"))?;
        Ok((dashed(id), v["name"].as_str().unwrap_or(name).to_string()))
    }

    /// Whitelist or op a player. Running server: whitelist via file + reload, ops via command.
    async fn set_player(&self, id: &str, p: PlayerReq) -> Result<()> {
        let dir = self.dir(id)?;
        // GeyserMC may not know a gamertag even after a join attempt, so ask our own log first.
        let seen = || {
            let log = fs::read(dir.join("logs/latest.log")).ok()?;
            seen_floodgate_player(&String::from_utf8_lossy(&log), &p.name)
        };
        let (uuid, name) = if !p.uuid.is_empty() {
            (p.uuid, p.name)
        } else if let Some(found) = p.bedrock.then(seen).flatten() {
            found
        } else {
            self.resolve_player(&p.name, p.bedrock).await?
        };
        if !safe_name(&name) || name.contains(' ') {
            bail!("invalid player name");
        }
        let rt = self.rt(id).await;
        let mut r = rt.lock().await;
        let live = r.stdin.is_some();
        match p.list.as_str() {
            "whitelist" => {
                edit_list(
                    &dir.join("whitelist.json"),
                    &uuid,
                    (!p.remove).then(|| json!({ "uuid": uuid, "name": name })),
                )?;
                if live {
                    r.send("whitelist reload").await?;
                }
            }
            // ponytail: live op/deop of a Bedrock name needs them to have joined this run (name cache).
            "ops" if live => {
                r.send(&format!("{} {name}", if p.remove { "deop" } else { "op" }))
                    .await?
            }
            "ops" => {
                let e =
                    json!({ "uuid": uuid, "name": name, "level": 4, "bypassesPlayerLimit": false });
                edit_list(&dir.join("ops.json"), &uuid, (!p.remove).then_some(e))?;
            }
            _ => bail!("unknown list"),
        }
        r.push(format!(
            "[panel] {} {name} {} {}",
            if p.remove { "removed" } else { "added" },
            if p.remove { "from" } else { "to" },
            p.list
        ));
        Ok(())
    }

    async fn log(&self, id: &str, msg: impl AsRef<str>) {
        self.rt(id)
            .await
            .lock()
            .await
            .push(format!("[panel] {}", msg.as_ref()));
    }

    /// Download the Fabric server launcher and all managed mods for the configured version.
    async fn install(&self, id: &str) -> Result<()> {
        let mut cfg = self.load(id)?;
        let dir = self.dir(id)?;
        let mc = cfg.mc_version.clone();
        let fabric = "https://meta.fabricmc.net/v2/versions";

        let loader = if cfg.loader_version.is_empty() {
            let v = self.get_json(&format!("{fabric}/loader/{mc}")).await?;
            let arr = v
                .as_array()
                .filter(|a| !a.is_empty())
                .ok_or_else(|| anyhow!("Fabric does not support Minecraft {mc}"))?;
            let pick = arr
                .iter()
                .find(|x| x["loader"]["stable"] == true)
                .unwrap_or(&arr[0]);
            pick["loader"]["version"]
                .as_str()
                .unwrap_or_default()
                .to_string()
        } else {
            cfg.loader_version.clone()
        };
        let inst = self.get_json(&format!("{fabric}/installer")).await?;
        let inst = inst
            .as_array()
            .and_then(|a| a.iter().find(|x| x["stable"] == true).or(a.first()))
            .and_then(|x| x["version"].as_str())
            .ok_or_else(|| anyhow!("no Fabric installer found"))?
            .to_string();
        self.log(
            id,
            format!("installing Fabric loader {loader} for Minecraft {mc}"),
        )
        .await;
        self.download(
            &format!("{fabric}/loader/{mc}/{loader}/{inst}/server/jar"),
            &dir.join("server.jar"),
        )
        .await?;

        let mods = dir.join("mods");
        fs::create_dir_all(&mods)?;
        let old: Vec<String> = fs::read_to_string(mods.join(MANIFEST))
            .ok()
            .and_then(|s| serde_json::from_str(&s).ok())
            .unwrap_or_default();
        for f in old.iter().filter(|f| safe_name(f)) {
            let _ = fs::remove_file(mods.join(f));
        }

        let mut seen = HashSet::new();
        let mut files = Vec::new();
        let mut stack: Vec<(String, bool)> =
            cfg.mods.iter().rev().map(|m| (m.clone(), false)).collect();
        while let Some((p, is_dep)) = stack.pop() {
            if !seen.insert(p.clone()) {
                continue;
            }
            if is_dep {
                // Dependencies flagged client-only (e.g. Sodium) must not load on a dedicated server.
                if let Ok(proj) = self
                    .get_json(&format!("https://api.modrinth.com/v2/project/{p}"))
                    .await
                    && proj["server_side"] == "unsupported"
                {
                    continue;
                }
            }
            let url = format!(
                "https://api.modrinth.com/v2/project/{p}/version?loaders=%5B%22fabric%22%5D&game_versions=%5B%22{mc}%22%5D"
            );
            let vs = match self.get_json(&url).await {
                Ok(v) => v,
                Err(e) => {
                    self.log(id, format!("WARN mod '{p}' lookup failed: {e}"))
                        .await;
                    continue;
                }
            };
            let arr = vs.as_array().cloned().unwrap_or_default();
            let Some(v) = arr
                .iter()
                .find(|v| v["version_type"] == "release")
                .or(arr.first())
            else {
                self.log(
                    id,
                    format!("WARN mod '{p}' has no Fabric build for {mc}, skipped"),
                )
                .await;
                continue;
            };
            if let Some(pid) = v["project_id"].as_str()
                && pid != p
                && !seen.insert(pid.to_string())
            {
                continue;
            }
            let fl = v["files"]
                .as_array()
                .and_then(|f| f.iter().find(|x| x["primary"] == true).or(f.first()));
            let (Some(furl), Some(name)) = (
                fl.and_then(|f| f["url"].as_str()),
                fl.and_then(|f| f["filename"].as_str()),
            ) else {
                continue;
            };
            if !safe_name(name) {
                continue;
            }
            self.download(furl, &mods.join(name)).await?;
            self.log(id, format!("mod {name}")).await;
            files.push(name.to_string());
            for d in v["dependencies"].as_array().into_iter().flatten() {
                if d["dependency_type"] == "required"
                    && let Some(dep) = d["project_id"].as_str()
                {
                    stack.push((dep.to_string(), true));
                }
            }
        }
        fs::write(mods.join(MANIFEST), serde_json::to_string(&files)?)?;
        cfg.installed = sig(&cfg);
        self.save(id, &cfg)?;
        self.log(id, "install complete").await;
        Ok(())
    }

    /// Point Geyser at this server's Bedrock port and Floodgate auth. Geyser fills in the rest.
    fn patch_geyser(&self, dir: &FsPath, cfg: &Cfg) -> Result<()> {
        let p = dir.join("config/Geyser-Fabric/config.yml");
        let floodgate = cfg.mods.iter().any(|m| m == "floodgate");
        let Ok(text) = fs::read_to_string(&p) else {
            fs::create_dir_all(p.parent().unwrap())?;
            let auth = if floodgate { "floodgate" } else { "online" };
            return Ok(fs::write(
                &p,
                format!(
                    "bedrock:\n  port: {}\njava:\n  auth-type: {auth}\n",
                    cfg.bedrock_port
                ),
            )?);
        };
        let (mut section, mut done) = (String::new(), false);
        let out: Vec<String> = text
            .lines()
            .map(|l| {
                if !l.starts_with([' ', '#']) && !l.is_empty() {
                    section = l.trim_end_matches(':').to_string();
                }
                let t = l.trim_start();
                let indent = &l[..l.len() - t.len()];
                if section == "bedrock" && !done && t.starts_with("port:") {
                    done = true;
                    format!("{indent}port: {}", cfg.bedrock_port)
                } else if floodgate && t.starts_with("auth-type:") {
                    format!("{indent}auth-type: floodgate")
                } else {
                    l.to_string()
                }
            })
            .collect();
        Ok(fs::write(&p, out.join("\n") + "\n")?)
    }

    async fn backup(&self, id: &str) -> Result<()> {
        let dir = self.dir(id)?;
        let level = read_props(&dir.join("server.properties"))
            .into_iter()
            .find(|(k, _)| k == "level-name")
            .map(|(_, v)| v)
            .unwrap_or_else(|| "world".into());
        if !safe_name(&level) || !dir.join(&level).is_dir() {
            bail!("no world folder to back up yet");
        }
        let rt = self.rt(id).await;
        let live = rt.lock().await.stdin.is_some();
        if live {
            let mut r = rt.lock().await;
            r.send("save-off").await?;
            r.send("save-all flush").await?;
            drop(r);
            sleep(Duration::from_secs(5)).await;
        }
        let out = self.data.join("backups").join(id);
        fs::create_dir_all(&out)?;
        let file = out.join(format!("{level}-{}.tar.gz", now_secs()));
        self.log(id, format!("backing up to {}", file.display()))
            .await;
        let st = Command::new("tar")
            .arg("-czf")
            .arg(&file)
            .arg("-C")
            .arg(&dir)
            .arg(&level)
            .status()
            .await;
        if live {
            let _ = rt.lock().await.send("save-on").await;
        }
        if !st?.success() {
            bail!("tar failed");
        }
        self.log(id, "backup complete").await;
        Ok(())
    }

    async fn start(self: &Arc<Self>, id: &str) -> Result<()> {
        let rt = self.rt(id).await;
        {
            let mut r = rt.lock().await;
            if r.status != "stopped" {
                bail!("server is {}", r.status);
            }
            r.status = "installing";
        }
        let res = self.spawn_server(id, &rt).await;
        if let Err(e) = &res {
            let mut r = rt.lock().await;
            r.push(format!("[panel] ERROR {e:#}"));
            r.status = "stopped";
        }
        res
    }

    async fn spawn_server(self: &Arc<Self>, id: &str, rt: &Shared) -> Result<()> {
        let dir = self.dir(id)?;
        let mut cfg = self.load(id)?;
        if cfg.installed != sig(&cfg) || !dir.join("server.jar").is_file() {
            let prev_mc = cfg.installed.split('|').next().unwrap_or_default();
            if !prev_mc.is_empty() && prev_mc != cfg.mc_version {
                self.log(
                    id,
                    format!(
                        "version change {prev_mc} -> {}: backing up world first",
                        cfg.mc_version
                    ),
                )
                .await;
                if let Err(e) = self.backup(id).await {
                    self.log(id, format!("WARN backup skipped: {e:#}")).await;
                }
            }
            self.install(id).await?;
            cfg = self.load(id)?;
        }
        write_props(
            &dir.join("server.properties"),
            &HashMap::from([("server-port".into(), cfg.port.to_string())]),
        )?;
        if cfg.mods.iter().any(|m| m == "geyser") {
            self.patch_geyser(&dir, &cfg)?;
        }
        let java = if cfg.java.is_empty() {
            pick_java(&cfg.mc_version)?
        } else {
            cfg.java.clone()
        };
        let mem = cfg.memory_mb.max(512);
        let mut args: Vec<String> = vec![format!("-Xms{mem}M"), format!("-Xmx{mem}M")];
        args.extend(JVM_FLAGS.iter().map(|s| s.to_string()));
        args.extend(cfg.jvm_args.split_whitespace().map(str::to_string));
        args.extend(["-jar", "server.jar", "nogui"].map(str::to_string));

        self.log(id, format!("$ {java} {}", args.join(" "))).await;
        let mut child = Command::new(&java)
            .current_dir(&dir)
            .args(&args)
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .kill_on_drop(true)
            .spawn()
            .with_context(|| format!("failed to run {java}"))?;

        let (ktx, mut krx) = oneshot::channel::<()>();
        {
            let mut r = rt.lock().await;
            r.stdin = child.stdin.take();
            r.pid = child.id();
            r.kill = Some(ktx);
            r.started = Some(Instant::now());
            r.status = "starting";
            r.run += 1;
        }
        pipe(rt.clone(), child.stdout.take());
        pipe(rt.clone(), child.stderr.take());
        let rt = rt.clone();
        tokio::spawn(async move {
            let st = tokio::select! {
                s = child.wait() => s,
                Ok(()) = &mut krx => { let _ = child.kill().await; child.wait().await }
            };
            let mut r = rt.lock().await;
            r.push(format!(
                "[panel] server exited ({})",
                st.map(|s| s.to_string()).unwrap_or_else(|e| e.to_string())
            ));
            r.status = "stopped";
            r.stdin = None;
            r.pid = None;
            r.kill = None;
            r.started = None;
        });
        Ok(())
    }

    async fn stop(&self, id: &str) -> Result<()> {
        let rt = self.rt(id).await;
        let mut r = rt.lock().await;
        if !matches!(r.status, "running" | "starting") {
            bail!("server is {}", r.status);
        }
        r.send("stop").await?;
        r.status = "stopping";
        let run = r.run;
        drop(r);
        tokio::spawn(async move {
            sleep(Duration::from_secs(90)).await;
            let mut r = rt.lock().await;
            if r.status == "stopping" && r.run == run {
                r.push("[panel] stop timed out, killing");
                if let Some(k) = r.kill.take() {
                    let _ = k.send(());
                }
            }
        });
        Ok(())
    }

    async fn wait_stopped(&self, id: &str) -> bool {
        let rt = self.rt(id).await;
        for _ in 0..480 {
            if rt.lock().await.status == "stopped" {
                return true;
            }
            sleep(Duration::from_millis(250)).await;
        }
        false
    }

    async fn summary(&self, id: &str) -> Result<Value> {
        let cfg = self.load(id)?;
        let rt = self.rt(id).await;
        let r = rt.lock().await;
        Ok(json!({
            "id": id, "cfg": cfg, "status": r.status,
            "rss_mb": r.pid.and_then(rss_mb),
            "uptime": r.started.map(|s| s.elapsed().as_secs()),
            "pending": cfg.installed != sig(&cfg),
        }))
    }
}

fn pipe<T: AsyncRead + Unpin + Send + 'static>(rt: Shared, stream: Option<T>) {
    let Some(s) = stream else { return };
    tokio::spawn(async move {
        let mut br = BufReader::new(s);
        let mut buf = Vec::new();
        loop {
            buf.clear();
            match br.read_until(b'\n', &mut buf).await {
                Ok(0) | Err(_) => break,
                Ok(_) => {
                    let line = String::from_utf8_lossy(&buf).trim_end().to_string();
                    let mut r = rt.lock().await;
                    if r.status == "starting" && line.contains("Done (") {
                        r.status = "running";
                    }
                    r.push(line);
                }
            }
        }
    });
}

// ---------- http ----------

async fn meta(State(app): S) -> R<Json<Value>> {
    let games = app
        .get_json("https://meta.fabricmc.net/v2/versions/game")
        .await
        .unwrap_or(json!([]));
    let versions: Vec<&str> = games
        .as_array()
        .into_iter()
        .flatten()
        .filter(|g| g["stable"] == true)
        .filter_map(|g| g["version"].as_str())
        .collect();
    let javas: Vec<Value> = javas()
        .into_iter()
        .map(|(m, p)| json!({ "major": m, "path": p }))
        .collect();
    let public_ip = async {
        app.http
            .get("https://api.ipify.org")
            .timeout(Duration::from_secs(4))
            .send()
            .await
            .ok()?
            .text()
            .await
            .ok()
    }
    .await
    .filter(|s| s.parse::<std::net::IpAddr>().is_ok())
    .unwrap_or_default();
    Ok(Json(json!({
        "lan_ip": lan_ip(), "public_ip": public_ip, "versions": versions, "javas": javas,
        "prism": prism_instances(), "data_dir": app.data,
    })))
}

async fn list(State(app): S) -> R<Json<Vec<Value>>> {
    let mut out = vec![];
    for id in app.ids() {
        out.push(app.summary(&id).await?);
    }
    Ok(Json(out))
}

#[derive(Deserialize)]
struct NewServer {
    name: String,
    mc_version: String,
    memory_mb: Option<u32>,
    #[serde(default)]
    mods: Vec<String>,
    #[serde(default)]
    eula: bool,
    #[serde(default)]
    owner: String, // Java name: whitelisted and op'd before first start
}

#[derive(Deserialize)]
struct PlayerReq {
    list: String, // whitelist | ops
    #[serde(default)]
    name: String,
    #[serde(default)]
    bedrock: bool,
    #[serde(default)]
    uuid: String, // set for players already in a list: skips the lookup
    #[serde(default)]
    remove: bool,
}

async fn create(State(app): S, Json(n): Json<NewServer>) -> R<Json<Value>> {
    if !n.eula {
        return Err(anyhow!("you must accept the Minecraft EULA").into());
    }
    if n.mc_version.trim().is_empty() || n.name.trim().is_empty() {
        return Err(anyhow!("name and version are required").into());
    }
    let owner = match n.owner.trim() {
        "" => None,
        o => Some(app.resolve_player(o, false).await?),
    };
    let mut base: String = n
        .name
        .to_lowercase()
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() { c } else { '-' })
        .collect();
    base = base
        .split('-')
        .filter(|s| !s.is_empty())
        .collect::<Vec<_>>()
        .join("-");
    if base.is_empty() {
        base = "server".into();
    }
    let ids = app.ids();
    let id = (1..)
        .map(|i| {
            if i == 1 {
                base.clone()
            } else {
                format!("{base}-{i}")
            }
        })
        .find(|c| !ids.contains(c))
        .unwrap();
    let cfgs: Vec<Cfg> = ids.iter().filter_map(|i| app.load(i).ok()).collect();
    let free = |start: u16, used: Vec<u16>| (start..).find(|p| !used.contains(p)).unwrap();
    let cfg = Cfg {
        name: n.name.trim().into(),
        mc_version: n.mc_version.trim().into(),
        memory_mb: n.memory_mb.unwrap_or(4096),
        port: free(25565, cfgs.iter().map(|c| c.port).collect()),
        bedrock_port: free(19132, cfgs.iter().map(|c| c.bedrock_port).collect()),
        mods: n.mods,
        ..Default::default()
    };
    let dir = app.dir(&id)?;
    fs::create_dir_all(&dir)?;
    app.save(&id, &cfg)?;
    fs::write(
        dir.join("eula.txt"),
        "# Accepted in mc-panel (https://aka.ms/MinecraftEULA)\neula=true\n",
    )?;
    // Friends-server defaults. Whitelist stays on (the server faces the internet); the owner is added below.
    let mut props = HashMap::from([
        ("server-port".to_string(), cfg.port.to_string()),
        ("motd".into(), cfg.name.clone()),
        ("view-distance".into(), "12".into()),
        ("simulation-distance".into(), "10".into()),
        ("difficulty".into(), "normal".into()),
        ("spawn-protection".into(), "0".into()),
        ("white-list".into(), "true".into()),
        ("enforce-whitelist".into(), "true".into()),
    ]);
    if cfg.mods.iter().any(|m| m == "geyser") {
        // Bedrock players otherwise get kicked on chat (no Java chat signing)
        // and for "flying" when Bedrock movement desyncs.
        props.insert("enforce-secure-profile".into(), "false".into());
        props.insert("allow-flight".into(), "true".into());
    }
    write_props(&dir.join("server.properties"), &props)?;
    if let Some((uuid, name)) = owner {
        edit_list(
            &dir.join("whitelist.json"),
            &uuid,
            Some(json!({ "uuid": uuid, "name": name })),
        )?;
        let op = json!({ "uuid": uuid, "name": name, "level": 4, "bypassesPlayerLimit": false });
        edit_list(&dir.join("ops.json"), &uuid, Some(op))?;
    }
    Ok(Json(json!({ "id": id })))
}

async fn detail(State(app): S, Path(id): Path<String>) -> R<Json<Value>> {
    let mut v = app.summary(&id).await?;
    let dir = app.dir(&id)?;
    let managed: Vec<String> = fs::read_to_string(dir.join("mods").join(MANIFEST))
        .ok()
        .and_then(|s| serde_json::from_str(&s).ok())
        .unwrap_or_default();
    let mut jars: Vec<String> = fs::read_dir(dir.join("mods"))
        .into_iter()
        .flatten()
        .flatten()
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .filter(|f| f.ends_with(".jar"))
        .collect();
    jars.sort();
    let backups: Vec<String> = fs::read_dir(app.data.join("backups").join(&id))
        .into_iter()
        .flatten()
        .flatten()
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .collect();
    v["props"] = json!(read_props(&dir.join("server.properties")));
    v["whitelist"] = read_list(&dir.join("whitelist.json"));
    v["ops"] = read_list(&dir.join("ops.json"));
    v["jars"] = json!(jars);
    v["managed"] = json!(managed);
    v["backups"] = json!(backups);
    v["dir"] = json!(dir);
    Ok(Json(v))
}

#[derive(Deserialize)]
struct Update {
    cfg: Cfg,
    #[serde(default)]
    props: HashMap<String, String>,
}

async fn update(State(app): S, Path(id): Path<String>, Json(u): Json<Update>) -> R<Json<Value>> {
    let old = app.load(&id)?;
    let mut c = u.cfg;
    if c.mc_version.trim().is_empty() {
        return Err(anyhow!("version is required").into());
    }
    if c.mc_version != old.mc_version && c.loader_version == old.loader_version {
        c.loader_version.clear(); // pinned loader may not exist for the new version
    }
    c.installed = old.installed;
    c.mods.retain(|m| !m.trim().is_empty());
    c.mods.dedup();
    app.save(&id, &c)?;
    let mut props = u.props;
    props.insert("server-port".into(), c.port.to_string());
    write_props(&app.dir(&id)?.join("server.properties"), &props)?;
    Ok(Json(app.summary(&id).await?))
}

async fn delete(State(app): S, Path(id): Path<String>) -> R<StatusCode> {
    let dir = app.dir(&id)?;
    if app.rt(&id).await.lock().await.status != "stopped" {
        return Err(anyhow!("stop the server first").into());
    }
    app.load(&id)?;
    fs::remove_dir_all(dir)?;
    app.rts.lock().await.remove(&id);
    Ok(StatusCode::NO_CONTENT)
}

#[derive(Deserialize, Default)]
struct ActionBody {
    #[serde(default)]
    instance: String,
}

async fn action(
    State(app): S,
    Path((id, act)): Path<(String, String)>,
    body: Option<Json<ActionBody>>,
) -> R<StatusCode> {
    let cfg = app.load(&id)?;
    let dir = app.dir(&id)?;
    let bg = |fut: std::pin::Pin<Box<dyn Future<Output = Result<()>> + Send>>| {
        let (app, id) = (app.clone(), id.clone());
        tokio::spawn(async move {
            if let Err(e) = fut.await {
                app.log(&id, format!("ERROR {e:#}")).await;
            }
        });
    };
    match act.as_str() {
        "start" => {
            let (a, i) = (app.clone(), id.clone());
            bg(Box::pin(async move { a.start(&i).await }));
        }
        "stop" => app.stop(&id).await?,
        "restart" => {
            let (a, i) = (app.clone(), id.clone());
            bg(Box::pin(async move {
                if a.stop(&i).await.is_ok() && !a.wait_stopped(&i).await {
                    bail!("server did not stop");
                }
                a.start(&i).await
            }));
        }
        "kill" => {
            if let Some(k) = app.rt(&id).await.lock().await.kill.take() {
                let _ = k.send(());
            }
        }
        "install" => {
            let rt = app.rt(&id).await;
            {
                let mut r = rt.lock().await;
                if r.status != "stopped" {
                    return Err(anyhow!("stop the server first").into());
                }
                r.status = "installing";
            }
            let (a, i) = (app.clone(), id.clone());
            bg(Box::pin(async move {
                let res = a.install(&i).await;
                rt.lock().await.status = "stopped";
                res
            }));
        }
        "backup" => {
            let (a, i) = (app.clone(), id.clone());
            bg(Box::pin(async move { a.backup(&i).await }));
        }
        "open" => {
            Command::new("xdg-open").arg(&dir).spawn()?;
        }
        "play" => {
            let inst = body.map(|b| b.0).unwrap_or_default().instance;
            if !prism_instances().iter().any(|p| p["id"] == inst.as_str()) {
                return Err(anyhow!("unknown Prism instance '{inst}'").into());
            }
            let server = format!("127.0.0.1:{}", cfg.port);
            let mut cmd = if which("prismlauncher") {
                Command::new("prismlauncher")
            } else {
                let mut c = Command::new("flatpak");
                c.args(["run", "org.prismlauncher.PrismLauncher"]);
                c
            };
            let mut child = cmd.args(["--launch", &inst, "--server", &server]).spawn()?;
            tokio::spawn(async move { child.wait().await });
        }
        _ => return Err(anyhow!("unknown action").into()),
    }
    Ok(StatusCode::ACCEPTED)
}

fn which(bin: &str) -> bool {
    std::env::var("PATH")
        .unwrap_or_default()
        .split(':')
        .any(|d| FsPath::new(d).join(bin).is_file())
}

#[derive(Deserialize)]
struct Cmd {
    cmd: String,
}

async fn command(State(app): S, Path(id): Path<String>, Json(c): Json<Cmd>) -> R<StatusCode> {
    app.dir(&id)?;
    let rt = app.rt(&id).await;
    let mut r = rt.lock().await;
    r.push(format!("> {}", c.cmd));
    r.send(&c.cmd).await?;
    Ok(StatusCode::NO_CONTENT)
}

async fn players(State(app): S, Path(id): Path<String>, Json(p): Json<PlayerReq>) -> R<StatusCode> {
    app.load(&id)?;
    app.set_player(&id, p).await?;
    Ok(StatusCode::NO_CONTENT)
}

#[derive(Deserialize)]
struct Since {
    since: Option<usize>,
}

async fn logs(State(app): S, Path(id): Path<String>, Query(q): Query<Since>) -> R<Json<Value>> {
    app.dir(&id)?;
    let rt = app.rt(&id).await;
    let r = rt.lock().await;
    let first = r.total - r.log.len();
    let since = q.since.unwrap_or(0).clamp(first, r.total);
    let lines: Vec<&String> = r.log.iter().skip(since - first).collect();
    Ok(Json(
        json!({ "next": r.total, "lines": lines, "status": r.status }),
    ))
}

#[derive(Deserialize)]
struct Search {
    q: String,
    mc: String,
}

async fn mod_search(State(app): S, Query(s): Query<Search>) -> R<Json<Value>> {
    let facets = json!([
        ["categories:fabric"],
        [format!("versions:{}", s.mc)],
        ["server_side:required", "server_side:optional"]
    ]);
    let url = reqwest::Url::parse_with_params(
        "https://api.modrinth.com/v2/search",
        &[
            ("query", s.q.as_str()),
            ("facets", &facets.to_string()),
            ("limit", "20"),
        ],
    )?;
    let v = app.get_json(url.as_str()).await?;
    let hits: Vec<Value> = v["hits"]
        .as_array()
        .into_iter()
        .flatten()
        .map(|h| json!({ "slug": h["slug"], "title": h["title"], "description": h["description"], "icon": h["icon_url"], "downloads": h["downloads"] }))
        .collect();
    Ok(Json(json!(hits)))
}

/// Blocks DNS rebinding (Host check) and cross-site form posts (custom header forces CORS preflight).
async fn guard(req: Request, next: Next) -> Response {
    let host = req
        .headers()
        .get("host")
        .and_then(|h| h.to_str().ok())
        .unwrap_or("");
    let host = host.rsplit_once(':').map_or(host, |x| x.0);
    if !matches!(host, "127.0.0.1" | "localhost" | "[::1]") {
        return (StatusCode::FORBIDDEN, "panel only answers on localhost").into_response();
    }
    if req.method() != Method::GET && !req.headers().contains_key("x-panel") {
        return (StatusCode::FORBIDDEN, "missing x-panel header").into_response();
    }
    next.run(req).await
}

#[tokio::main]
async fn main() -> Result<()> {
    let data = std::env::var("MC_PANEL_DATA")
        .map(PathBuf::from)
        .unwrap_or_else(|_| PathBuf::from("data"));
    fs::create_dir_all(data.join("servers"))?;
    let data = data.canonicalize()?;
    let port: u16 = std::env::var("MC_PANEL_PORT")
        .ok()
        .and_then(|p| p.parse().ok())
        .unwrap_or(8765);
    let app = Arc::new(App {
        data,
        http: reqwest::Client::builder()
            .user_agent(UA)
            .timeout(Duration::from_secs(300))
            .build()?,
        rts: Mutex::new(HashMap::new()),
    });

    let router = Router::new()
        .route("/", get(|| async { Html(include_str!("index.html")) }))
        .route("/api/meta", get(meta))
        .route("/api/servers", get(list).post(create))
        .route("/api/servers/{id}", get(detail).put(update).delete(delete))
        .route("/api/servers/{id}/logs", get(logs))
        .route("/api/servers/{id}/command", post(command))
        .route("/api/servers/{id}/players", post(players))
        .route("/api/servers/{id}/{action}", post(action))
        .route("/api/mods/search", get(mod_search))
        .layer(middleware::from_fn(guard))
        .with_state(app.clone());

    let listener = tokio::net::TcpListener::bind(("127.0.0.1", port)).await?;
    println!(
        "mc-panel on http://127.0.0.1:{port}  (data: {})",
        app.data.display()
    );
    axum::serve(listener, router)
        .with_graceful_shutdown(shutdown_signal())
        .await?;

    println!("stopping running servers...");
    let ids: Vec<String> = app.rts.lock().await.keys().cloned().collect();
    for id in &ids {
        let _ = app.stop(id).await;
    }
    for id in &ids {
        app.wait_stopped(id).await;
    }
    Ok(())
}

async fn shutdown_signal() {
    let mut term = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
        .expect("signal handler");
    tokio::select! { _ = tokio::signal::ctrl_c() => {}, _ = term.recv() => {} }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn java_requirements() {
        assert_eq!(need_java("1.8.9"), 8);
        assert_eq!(need_java("1.17.1"), 16);
        assert_eq!(need_java("1.20.4"), 17);
        assert_eq!(need_java("1.20.5"), 21);
        assert_eq!(need_java("1.21.11"), 21);
        assert_eq!(need_java("26.3"), 25);
    }

    #[test]
    fn player_uuids() {
        assert_eq!(
            floodgate_uuid(2535428580237578),
            "00000000-0000-0000-0009-01f577e0e10a"
        );
        assert_eq!(
            dashed("069a79f444e94726a5befca90e38aaf5"),
            "069a79f4-44e9-4726-a5be-fca90e38aaf5"
        );
        let p = std::env::temp_dir().join(format!("mcpanel-list-{}.json", std::process::id()));
        edit_list(&p, "a", Some(json!({ "uuid": "a", "name": "x" }))).unwrap();
        edit_list(&p, "a", Some(json!({ "uuid": "a", "name": "y" }))).unwrap();
        edit_list(&p, "b", Some(json!({ "uuid": "b", "name": "z" }))).unwrap();
        edit_list(&p, "b", None).unwrap();
        assert_eq!(read_list(&p), json!([{ "uuid": "a", "name": "y" }]));
        fs::remove_file(p).unwrap();
    }

    #[test]
    fn floodgate_player_from_log() {
        let log = "\
[21:00:00] [Server thread/INFO]: <Eve> Floodgate player who is logged in as .Bob 00000000-0000-0000-0000-000000000bad joined
[21:45:51] [pool-4-thread-1/INFO]: Floodgate player who is logged in as .Some_Long_Gamer 00000000-0000-0000-0009-01f6a5044216 joined
";
        assert_eq!(
            seen_floodgate_player(log, " some long gamertag "),
            Some((
                "00000000-0000-0000-0009-01f6a5044216".into(),
                ".Some_Long_Gamer".into()
            ))
        );
        assert_eq!(seen_floodgate_player(log, "Bob"), None);
        assert_eq!(seen_floodgate_player(log, "Some"), None);
    }

    #[test]
    fn props_merge_keeps_order_and_comments() {
        let dir = std::env::temp_dir().join(format!("mcpanel-test-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let p = dir.join("server.properties");
        fs::write(&p, "#c\nmotd=a=b\nview-distance=10\n").unwrap();
        let ch = HashMap::from([
            ("view-distance".to_string(), "16".to_string()),
            ("pvp".into(), "false\nop=me".into()),
            ("bad key".into(), "x".into()),
        ]);
        write_props(&p, &ch).unwrap();
        assert_eq!(
            fs::read_to_string(&p).unwrap(),
            "#c\nmotd=a=b\nview-distance=16\npvp=falseop=me\n"
        );
        assert_eq!(read_props(&p)[0], ("motd".into(), "a=b".into()));
        fs::remove_dir_all(dir).unwrap();
    }
}
