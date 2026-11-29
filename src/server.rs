//! Server lifecycle: config, install (Fabric + Modrinth), start/stop, backups.

use crate::{files::*, host::*};
use anyhow::{Context, Result, anyhow, bail};
use axum::http::StatusCode;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{
    collections::{HashMap, HashSet, VecDeque},
    fs,
    path::{Path as FsPath, PathBuf},
    sync::Arc,
    time::{Duration, Instant},
};
use tokio::{
    io::{AsyncBufReadExt, AsyncRead, AsyncWriteExt, BufReader},
    process::{ChildStdin, Command},
    sync::{Mutex, oneshot},
    time::sleep,
};

pub const UA: &str = "mc-panel/0.1 (local server manager)";
pub const LOG_CAP: usize = 5000;
pub const MANIFEST: &str = ".panel-managed.json";
// Aikar's G1 flags, minus options removed in newer JDKs.
pub const JVM_FLAGS: &[&str] = &[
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
pub struct Cfg {
    pub name: String,
    pub mc_version: String,
    pub loader_version: String, // empty = latest stable
    pub memory_mb: u32,
    pub java: String, // empty = auto-pick by Minecraft version
    pub jvm_args: String,
    pub port: u16,
    pub bedrock_port: u16,
    pub mods: Vec<String>, // Modrinth slugs or ids; required deps resolve automatically
    pub installed: String, // signature of the last successful install
}

pub fn sig(c: &Cfg) -> String {
    format!("{}|{}|{}", c.mc_version, c.loader_version, c.mods.join(","))
}

pub struct Rt {
    pub status: &'static str, // stopped | installing | starting | running | stopping
    pub log: VecDeque<String>,
    pub total: usize,
    pub stdin: Option<ChildStdin>,
    pub kill: Option<oneshot::Sender<()>>,
    pub pid: Option<u32>,
    pub started: Option<Instant>,
    pub run: u64,
}

impl Rt {
    pub fn push(&mut self, line: impl Into<String>) {
        self.log.push_back(line.into());
        self.total += 1;
        if self.log.len() > LOG_CAP {
            self.log.pop_front();
        }
    }
    pub async fn send(&mut self, cmd: &str) -> Result<()> {
        let si = self
            .stdin
            .as_mut()
            .ok_or_else(|| anyhow!("server is not running"))?;
        si.write_all(format!("{}\n", cmd.replace(['\r', '\n'], " ")).as_bytes())
            .await?;
        Ok(si.flush().await?)
    }
}

pub type Shared = Arc<Mutex<Rt>>;

pub struct App {
    pub data: PathBuf,
    pub http: reqwest::Client,
    pub rts: Mutex<HashMap<String, Shared>>,
    /// Fabric versions + public IP, cached so the panel does not wait on the network per load.
    pub online: Mutex<Option<(Instant, Value)>>,
}

impl App {
    pub fn dir(&self, id: &str) -> Result<PathBuf> {
        if id.is_empty()
            || !id
                .bytes()
                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
        {
            bail!("invalid server id");
        }
        Ok(self.data.join("servers").join(id))
    }

    pub fn load(&self, id: &str) -> Result<Cfg> {
        let p = self.dir(id)?.join("panel.json");
        Ok(serde_json::from_str(
            &fs::read_to_string(&p).with_context(|| format!("server '{id}' not found"))?,
        )?)
    }

    pub fn save(&self, id: &str, c: &Cfg) -> Result<()> {
        write_atomic(
            &self.dir(id)?.join("panel.json"),
            serde_json::to_string_pretty(c)?,
        )
    }

    pub fn ids(&self) -> Vec<String> {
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

    pub async fn rt(&self, id: &str) -> Shared {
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

    pub async fn get_json(&self, url: &str) -> Result<Value> {
        Ok(self
            .http
            .get(url)
            .send()
            .await?
            .error_for_status()?
            .json()
            .await?)
    }

    /// `{versions, public_ip}` from the network, cached for 10 minutes once Fabric answered.
    /// The lock is held while fetching so concurrent page loads share one request.
    pub async fn online_meta(&self) -> Value {
        let mut cache = self.online.lock().await;
        if let Some((at, v)) = &*cache
            && at.elapsed() < Duration::from_secs(600)
        {
            return v.clone();
        }
        let t = Duration::from_secs(5);
        let (games, ip) = tokio::join!(
            async {
                let r = self
                    .http
                    .get("https://meta.fabricmc.net/v2/versions/game")
                    .timeout(t)
                    .send()
                    .await
                    .ok()?;
                r.error_for_status().ok()?.json::<Value>().await.ok()
            },
            async {
                let r = self
                    .http
                    .get("https://api.ipify.org")
                    .timeout(t)
                    .send()
                    .await
                    .ok()?;
                r.text().await.ok()
            }
        );
        let versions: Vec<&str> = games
            .as_ref()
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .filter(|g| g["stable"] == true)
            .filter_map(|g| g["version"].as_str())
            .collect();
        let public_ip = ip
            .filter(|s| s.parse::<std::net::IpAddr>().is_ok())
            .unwrap_or_default();
        let v = json!({ "versions": versions, "public_ip": public_ip });
        if !versions.is_empty() {
            *cache = Some((Instant::now(), v.clone()));
        }
        v
    }

    pub async fn download(&self, url: &str, to: &FsPath) -> Result<()> {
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
    pub async fn resolve_player(&self, name: &str, bedrock: bool) -> Result<(String, String)> {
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
    pub async fn set_player(&self, id: &str, p: PlayerReq) -> Result<()> {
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

    pub async fn log(&self, id: &str, msg: impl AsRef<str>) {
        self.rt(id)
            .await
            .lock()
            .await
            .push(format!("[panel] {}", msg.as_ref()));
    }

    /// Download the Fabric server launcher and all managed mods for the configured version.
    pub async fn install(&self, id: &str) -> Result<()> {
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
    pub fn patch_geyser(&self, dir: &FsPath, cfg: &Cfg) -> Result<()> {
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

    pub async fn backup(&self, id: &str) -> Result<()> {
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

    pub async fn start(self: &Arc<Self>, id: &str) -> Result<()> {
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

    pub async fn spawn_server(self: &Arc<Self>, id: &str, rt: &Shared) -> Result<()> {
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

    pub async fn stop(&self, id: &str) -> Result<()> {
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

    pub async fn wait_stopped(&self, id: &str) -> bool {
        let rt = self.rt(id).await;
        for _ in 0..480 {
            if rt.lock().await.status == "stopped" {
                return true;
            }
            sleep(Duration::from_millis(250)).await;
        }
        false
    }

    pub async fn summary(&self, id: &str) -> Result<Value> {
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

pub fn pipe<T: AsyncRead + Unpin + Send + 'static>(rt: Shared, stream: Option<T>) {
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

#[derive(Deserialize)]
pub struct PlayerReq {
    pub list: String, // whitelist | ops
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub bedrock: bool,
    #[serde(default)]
    pub uuid: String, // set for players already in a list: skips the lookup
    #[serde(default)]
    pub remove: bool,
}
