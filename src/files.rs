//! server.properties, whitelist/ops JSON and Floodgate player helpers.

use anyhow::Result;
use serde_json::{Value, json};
use std::{
    collections::HashMap,
    fs,
    path::Path,
    time::{SystemTime, UNIX_EPOCH},
};

/// Write via a temp file and rename, so a crash mid-write never leaves a truncated file.
pub fn write_atomic(p: &Path, data: impl AsRef<[u8]>) -> Result<()> {
    let mut tmp = p.as_os_str().to_owned();
    tmp.push(".tmp");
    fs::write(&tmp, data)?;
    Ok(fs::rename(&tmp, p)?)
}

pub fn safe_name(s: &str) -> bool {
    !s.is_empty() && !s.contains(['/', '\\']) && s != "." && s != ".."
}

pub fn read_props(p: &Path) -> Vec<(String, String)> {
    fs::read_to_string(p)
        .unwrap_or_default()
        .lines()
        .filter(|l| !l.starts_with('#'))
        .filter_map(|l| l.split_once('='))
        .map(|(k, v)| (k.trim().to_string(), v.to_string()))
        .collect()
}

pub fn write_props(p: &Path, changes: &HashMap<String, String>) -> Result<()> {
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
    write_atomic(p, out)
}

/// Replace (or with `entry: None`, drop) the player `uuid` in whitelist.json / ops.json.
pub fn edit_list(p: &Path, uuid: &str, entry: Option<Value>) -> Result<()> {
    let mut v: Vec<Value> = fs::read_to_string(p)
        .ok()
        .and_then(|s| serde_json::from_str(&s).ok())
        .unwrap_or_default();
    v.retain(|e| e["uuid"] != uuid);
    v.extend(entry);
    write_atomic(p, serde_json::to_string_pretty(&v)?)
}

pub fn read_list(p: &Path) -> Value {
    fs::read_to_string(p)
        .ok()
        .and_then(|s| serde_json::from_str(&s).ok())
        .unwrap_or(json!([]))
}

pub fn dashed(hex: &str) -> String {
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
pub fn seen_floodgate_player(log: &str, gamertag: &str) -> Option<(String, String)> {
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
pub fn floodgate_uuid(xuid: u64) -> String {
    format!(
        "00000000-0000-0000-{:04x}-{:012x}",
        xuid >> 48,
        xuid & 0xffff_ffff_ffff
    )
}

pub fn now_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;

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
