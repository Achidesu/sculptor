//! Whitelist managed from the console, stored in Minecraft's own `whitelist.json`
//! format so the file from a Minecraft server can be dropped in as is.
//!
//! Console: `whitelist add <name> | remove <name> | list | on | off`.
//! `data/whitelist.json` is re-read every 10 s, so uploading a new file needs no restart.
//! The on/off switch lives in `data/whitelist_state.json` (Minecraft's format has no place for it).
//! Small files, so plain blocking `std::fs` is used.

use std::{io, path::Path, sync::RwLock};

use serde::{Deserialize, Serialize};
use tokio::io::{AsyncBufReadExt, BufReader};
use tracing::{error, info, warn};
use uuid::Uuid;

use crate::state::AppState;

const LIST_FILE: &str = "data/whitelist.json";
const STATE_FILE: &str = "data/whitelist_state.json";
const USAGE: &str = "usage: whitelist add <name> | remove <name> | list | on | off";

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct WhitelistedPlayer {
    pub uuid: Uuid,
    #[serde(default)]
    pub name: String,
}

#[derive(Serialize, Deserialize)]
struct StateFile {
    enabled: bool,
}

#[derive(Debug, Default)]
struct Inner {
    enabled: bool,
    players: Vec<WhitelistedPlayer>,
}

#[derive(Debug, Default)]
pub struct Whitelist {
    inner: RwLock<Inner>,
}

/// A missing file is an empty list; anything unreadable is an error.
fn read_list(path: &Path) -> Result<Vec<WhitelistedPlayer>, String> {
    match std::fs::read_to_string(path) {
        Ok(data) => serde_json::from_str(&data).map_err(|e| e.to_string()),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(Vec::new()),
        Err(e) => Err(e.to_string()),
    }
}

/// Atomic: write a temp file, then rename over the real one.
fn write_atomic(path: &Path, data: &str) -> io::Result<()> {
    let tmp = path.with_extension("tmp");
    std::fs::write(&tmp, data)?;
    std::fs::rename(tmp, path)
}

impl Whitelist {
    pub fn load() -> Self {
        // No state file = off. A state file that exists but is broken = on (fail closed).
        let enabled = match std::fs::read_to_string(STATE_FILE) {
            Err(_) => false,
            Ok(s) => serde_json::from_str::<StateFile>(&s).map(|s| s.enabled).unwrap_or_else(|e| {
                error!("Can't parse {STATE_FILE}: {e}. Treating the whitelist as ON");
                true
            }),
        };
        let players = read_list(Path::new(LIST_FILE)).unwrap_or_else(|e| {
            error!("Can't read {LIST_FILE}: {e}. Starting with an empty list");
            Vec::new()
        });
        Self { inner: RwLock::new(Inner { enabled, players }) }
    }

    pub fn allows(&self, uuid: &Uuid) -> bool {
        let i = self.inner.read().unwrap();
        !i.enabled || i.players.iter().any(|p| &p.uuid == uuid)
    }

    fn enabled(&self) -> bool {
        self.inner.read().unwrap().enabled
    }

    fn players(&self) -> Vec<WhitelistedPlayer> {
        self.inner.read().unwrap().players.clone()
    }

    fn set_enabled(&self, enabled: bool) -> io::Result<()> {
        self.inner.write().unwrap().enabled = enabled;
        write_atomic(Path::new(STATE_FILE), &serde_json::to_string(&StateFile { enabled })?)
    }

    /// Returns false when the UUID is already listed.
    fn add(&self, player: WhitelistedPlayer) -> bool {
        let mut i = self.inner.write().unwrap();
        if i.players.iter().any(|p| p.uuid == player.uuid) {
            return false;
        }
        i.players.push(player);
        true
    }

    fn remove(&self, name: &str) -> Option<WhitelistedPlayer> {
        let mut i = self.inner.write().unwrap();
        let pos = i.players.iter().position(|p| p.name.eq_ignore_ascii_case(name))?;
        Some(i.players.remove(pos))
    }

    /// Replaces the list, returns true when it changed.
    fn set_players(&self, players: Vec<WhitelistedPlayer>) -> bool {
        let mut i = self.inner.write().unwrap();
        if i.players == players {
            return false;
        }
        i.players = players;
        true
    }

    fn save_list(&self) -> io::Result<()> {
        // to_string_pretty uses 2 spaces, same as Minecraft
        write_atomic(Path::new(LIST_FILE), &serde_json::to_string_pretty(&self.players())?)
    }
}

#[derive(Debug, PartialEq)]
enum Cmd {
    Add(String),
    Remove(String),
    List,
    On,
    Off,
}

/// `None` = not a whitelist command, ignore the line.
fn parse(line: &str) -> Option<Result<Cmd, String>> {
    let mut words = line.split_whitespace();
    if !words.next()?.trim_start_matches('/').eq_ignore_ascii_case("whitelist") {
        return None;
    }
    let sub = words.next().map(str::to_ascii_lowercase);
    let cmd = match (sub.as_deref(), words.next(), words.next()) {
        (Some("add"), Some(n), None) => Cmd::Add(n.into()),
        (Some("remove"), Some(n), None) => Cmd::Remove(n.into()),
        (Some("list"), None, None) => Cmd::List,
        (Some("on"), None, None) => Cmd::On,
        (Some("off"), None, None) => Cmd::Off,
        _ => return Some(Err(USAGE.into())),
    };
    Some(Ok(cmd))
}

fn valid_name(name: &str) -> bool {
    (1..=16).contains(&name.len()) && name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_')
}

async fn lookup(client: &reqwest::Client, name: &str) -> Result<WhitelistedPlayer, String> {
    #[derive(Deserialize)]
    struct Profile {
        id: Uuid, // 32 hex chars without dashes, which Uuid accepts
        name: String,
    }
    let resp = client
        .get(format!("https://api.mojang.com/users/profiles/minecraft/{name}"))
        .send()
        .await
        .map_err(|e| format!("Mojang lookup failed: {e}"))?;
    match resp.status().as_u16() {
        200 => resp
            .json::<Profile>()
            .await
            .map(|p| WhitelistedPlayer { uuid: p.id, name: p.name })
            .map_err(|e| format!("unexpected Mojang reply: {e}")),
        204 | 404 => Err(format!("no Mojang player named {name}")),
        s => Err(format!("Mojang API answered HTTP {s}")),
    }
}

/// Kicks everyone the whitelist no longer lets in: drops the token and closes the websocket.
async fn enforce(state: &AppState) {
    let mut kick: Vec<Uuid> = state.user_manager.get_all_authenticated().iter().map(|e| *e.value()).collect();
    kick.extend(state.session.iter().map(|e| *e.key()));
    kick.sort();
    kick.dedup();
    for uuid in kick.into_iter().filter(|u| !state.whitelist.allows(u)) {
        state.user_manager.revoke(&uuid);
        let tx = state.session.get(&uuid).map(|t| t.clone());
        if let Some(tx) = tx {
            let _ = tx.send(crate::api::figura::SessionMessage::Banned).await;
        }
    }
}

async fn exec(state: &AppState, cmd: Cmd) -> Result<String, String> {
    let wl = &state.whitelist;
    let save = || wl.save_list().map_err(|e| format!("can't write {LIST_FILE}: {e}"));
    match cmd {
        Cmd::Add(name) => {
            if !valid_name(&name) {
                return Err(format!("{name} is not a valid Minecraft name"));
            }
            let player = lookup(&state.http_client, &name).await?;
            let msg = format!("added {} ({})", player.name, player.uuid);
            if !wl.add(player) {
                return Ok(format!("{name} is already whitelisted"));
            }
            save()?;
            Ok(msg)
        }
        Cmd::Remove(name) => {
            let player = wl.remove(&name).ok_or(format!("{name} is not whitelisted"))?;
            save()?;
            enforce(state).await;
            Ok(format!("removed {}", player.name))
        }
        Cmd::List => {
            let names: Vec<_> = wl.players().into_iter().map(|p| p.name).collect();
            let status = if wl.enabled() { "ON" } else { "OFF" };
            Ok(format!("whitelist is {status}, {} players: {}", names.len(), names.join(", ")))
        }
        Cmd::On | Cmd::Off => {
            let on = cmd == Cmd::On;
            wl.set_enabled(on).map_err(|e| format!("can't write {STATE_FILE}: {e}"))?;
            enforce(state).await;
            if on && wl.players().is_empty() {
                warn!("The whitelist is empty: nobody can log in");
            }
            Ok(format!("whitelist is now {}", if on { "ON" } else { "OFF" }))
        }
    }
}

/// Reads console input. Pelican forwards what is typed in the panel to stdin.
pub async fn console(state: AppState) {
    let mut lines = BufReader::new(tokio::io::stdin()).lines();
    while let Ok(Some(line)) = lines.next_line().await {
        match parse(&line) {
            None => {}
            Some(Err(e)) => warn!("{e}"),
            Some(Ok(cmd)) => match exec(&state, cmd).await {
                Ok(msg) => info!("{msg}"),
                Err(e) => warn!("whitelist: {e}"),
            },
        }
    }
}

/// Picks up edits and uploads of `whitelist.json`.
pub async fn watch(state: AppState) {
    let mut tick = tokio::time::interval(tokio::time::Duration::from_secs(10));
    let mut failing = false;
    loop {
        tick.tick().await;
        match read_list(Path::new(LIST_FILE)) {
            Ok(list) => {
                failing = false;
                if state.whitelist.set_players(list) {
                    info!("{LIST_FILE} changed, reloaded {} players", state.whitelist.players().len());
                    enforce(&state).await;
                }
            }
            // keep the previous list; log once per outage
            Err(e) => {
                if !failing {
                    error!("Can't read {LIST_FILE}: {e}. Keeping the previous list");
                }
                failing = true;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_commands() {
        assert_eq!(parse("whitelist add Steve"), Some(Ok(Cmd::Add("Steve".into()))));
        assert_eq!(parse("/Whitelist REMOVE steve"), Some(Ok(Cmd::Remove("steve".into()))));
        assert_eq!(parse("  whitelist   on "), Some(Ok(Cmd::On)));
        assert_eq!(parse("whitelist off"), Some(Ok(Cmd::Off)));
        assert_eq!(parse("whitelist list"), Some(Ok(Cmd::List)));
        assert!(matches!(parse("whitelist add"), Some(Err(_))));
        assert!(matches!(parse("whitelist add a b"), Some(Err(_))));
        assert!(matches!(parse("whitelist"), Some(Err(_))));
        assert_eq!(parse("say hello"), None);
        assert_eq!(parse(""), None);
    }

    #[test]
    fn validates_names() {
        assert!(valid_name("Steve_01"));
        assert!(!valid_name(""));
        assert!(!valid_name("a/../b"));
        assert!(!valid_name("12345678901234567"));
    }

    #[test]
    fn reads_minecraft_format_and_roundtrips() {
        let dir = std::env::temp_dir().join(format!("sculptor-wl-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("whitelist.json");

        assert_eq!(read_list(&file).unwrap(), vec![], "missing file = empty list");

        // as written by a Minecraft server
        let mc = "[\n  {\n    \"uuid\": \"66004548-4de5-49de-bade-9c3933d8eb97\",\n    \"name\": \"Shiroyashik\"\n  }\n]";
        std::fs::write(&file, mc).unwrap();
        let list = read_list(&file).unwrap();
        assert_eq!(list.len(), 1);

        // what we write must be byte-identical to what Minecraft writes
        write_atomic(&file, &serde_json::to_string_pretty(&list).unwrap()).unwrap();
        assert_eq!(std::fs::read_to_string(&file).unwrap(), mc);

        std::fs::write(&file, "not json").unwrap();
        assert!(read_list(&file).is_err());
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn gate_logic() {
        let wl = Whitelist::default();
        let (steve, alex) = (Uuid::from_u128(1), Uuid::from_u128(2));
        assert!(wl.allows(&alex), "off = everyone passes");
        assert!(wl.add(WhitelistedPlayer { uuid: steve, name: "Steve".into() }));
        assert!(!wl.add(WhitelistedPlayer { uuid: steve, name: "Steve".into() }), "no duplicates");
        wl.inner.write().unwrap().enabled = true;
        assert!(wl.allows(&steve));
        assert!(!wl.allows(&alex));
        assert_eq!(wl.remove("sTeVe").map(|p| p.uuid), Some(steve), "remove is case-insensitive");
        assert!(!wl.allows(&steve), "empty list denies everyone");
    }
}
