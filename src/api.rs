//! HTTP handlers.

use crate::{files::*, host::*, server::*};
use anyhow::{Result, anyhow, bail};
use axum::{
    Json,
    extract::{Path, Query, Request, State},
    http::{Method, StatusCode},
    middleware::Next,
    response::{IntoResponse, Response},
};
use serde::Deserialize;
use serde_json::{Value, json};

use std::{collections::HashMap, fs, sync::Arc, time::UNIX_EPOCH};
use tokio::process::Command;

pub type S = State<Arc<App>>;

pub struct E(anyhow::Error);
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
pub type R<T> = std::result::Result<T, E>;

pub async fn meta(State(app): S) -> R<Json<Value>> {
    let javas: Vec<Value> = javas()
        .into_iter()
        .map(|(m, p)| json!({ "major": m, "path": p }))
        .collect();
    let online = app.online_meta().await;
    Ok(Json(json!({
        "lan_ip": lan_ip(), "public_ip": online["public_ip"], "versions": online["versions"],
        "javas": javas, "prism": prism_instances(), "data_dir": app.data,
    })))
}

pub async fn list(State(app): S) -> R<Json<Vec<Value>>> {
    let mut out = vec![];
    for id in app.ids() {
        out.push(app.summary(&id).await?);
    }
    Ok(Json(out))
}

#[derive(Deserialize)]
pub struct NewServer {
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

pub async fn create(State(app): S, Json(n): Json<NewServer>) -> R<Json<Value>> {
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

pub async fn detail(State(app): S, Path(id): Path<String>) -> R<Json<Value>> {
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
    let mut backups: Vec<Value> = fs::read_dir(app.data.join("backups").join(&id))
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|e| {
            let m = e.metadata().ok()?;
            let at = m
                .modified()
                .ok()?
                .duration_since(UNIX_EPOCH)
                .ok()?
                .as_secs();
            let name = e.file_name().to_string_lossy().into_owned();
            Some(json!({ "name": name, "size": m.len(), "at": at }))
        })
        .collect();
    backups.sort_by_key(|b| std::cmp::Reverse(b["at"].as_u64()));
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
pub struct Update {
    cfg: Cfg,
    #[serde(default)]
    props: HashMap<String, String>,
}

pub async fn update(
    State(app): S,
    Path(id): Path<String>,
    Json(u): Json<Update>,
) -> R<Json<Value>> {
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

pub async fn delete(State(app): S, Path(id): Path<String>) -> R<StatusCode> {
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
pub struct ActionBody {
    #[serde(default)]
    instance: String,
}

pub async fn action(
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

#[derive(Deserialize)]
pub struct Cmd {
    cmd: String,
}

pub async fn command(State(app): S, Path(id): Path<String>, Json(c): Json<Cmd>) -> R<StatusCode> {
    app.dir(&id)?;
    let rt = app.rt(&id).await;
    let mut r = rt.lock().await;
    r.push(format!("> {}", c.cmd));
    r.send(&c.cmd).await?;
    Ok(StatusCode::NO_CONTENT)
}

pub async fn players(
    State(app): S,
    Path(id): Path<String>,
    Json(p): Json<PlayerReq>,
) -> R<StatusCode> {
    app.load(&id)?;
    app.set_player(&id, p).await?;
    Ok(StatusCode::NO_CONTENT)
}

#[derive(Deserialize)]
pub struct Since {
    since: Option<usize>,
}

pub async fn logs(State(app): S, Path(id): Path<String>, Query(q): Query<Since>) -> R<Json<Value>> {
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
pub struct Search {
    q: String,
    mc: String,
}

pub async fn mod_search(State(app): S, Query(s): Query<Search>) -> R<Json<Value>> {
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
pub async fn guard(req: Request, next: Next) -> Response {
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
