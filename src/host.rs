//! Host discovery: installed JVMs, Prism Launcher, LAN IP, process memory.

use anyhow::{Result, anyhow};
use serde_json::{Value, json};
use std::{
    fs,
    path::{Path, PathBuf},
};

pub fn need_java(mc: &str) -> u32 {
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

pub fn home() -> PathBuf {
    PathBuf::from(std::env::var("HOME").unwrap_or_default())
}

pub fn prism_root() -> Option<PathBuf> {
    let h = home();
    [
        h.join(".local/share/PrismLauncher"),
        h.join(".var/app/org.prismlauncher.PrismLauncher/data/PrismLauncher"),
    ]
    .into_iter()
    .find(|p| p.is_dir())
}

/// Installed JVMs as (major, path to java binary).
pub fn javas() -> Vec<(u32, String)> {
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

pub fn pick_java(mc: &str) -> Result<String> {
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

pub fn prism_instances() -> Vec<Value> {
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

pub fn lan_ip() -> String {
    // UDP connect sends no packet; it just picks the outbound interface.
    std::net::UdpSocket::bind("0.0.0.0:0")
        .and_then(|s| s.connect("192.0.2.1:9").map(|_| s))
        .and_then(|s| s.local_addr())
        .map(|a| a.ip().to_string())
        .unwrap_or_else(|_| "127.0.0.1".into())
}

pub fn rss_mb(pid: u32) -> Option<u64> {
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

pub fn which(bin: &str) -> bool {
    std::env::var("PATH")
        .unwrap_or_default()
        .split(':')
        .any(|d| Path::new(d).join(bin).is_file())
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
}
