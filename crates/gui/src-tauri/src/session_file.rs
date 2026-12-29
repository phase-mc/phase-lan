//! The current room for other Phase programs on this PC: `%LOCALAPPDATA%\Phase\session.json`.
//!
//! Phase Core (the launcher and the mod) reads the file to copy the invite link from the game and to
//! open a friend's world in one click. Phase only writes: nothing from this file is ever read back,
//! so another program cannot open a room or let anyone in through it.
//!
//! **What is in it.** The host: the short code, the game port, how many players are in the room and how
//! many wait for an answer. The guest: the local port of the friend's world, its name and game version.
//! The long ticket and device IDs are never written: they are permanent and reveal the address.
//!
//! **Life cycle.** The file exists only while a session is ready. It is rewritten on every change and
//! every [`HEARTBEAT`]; a reader ignores a file whose `updated_at` is older than 90 seconds, so a crash
//! of the program does not leave an "open" room behind.
//!
//! ```json
//! { "schema": 1, "updated_at": 1798550000000, "role": "host", "code": "K7F-2QX",
//!   "code_state": "ready", "port": 51234, "world_open": true,
//!   "players": 2, "max_players": 8, "waiting": 0 }
//! { "schema": 1, "updated_at": 1798550000000, "role": "guest", "online": true, "port": 25570,
//!   "world": "Our world", "game_version": "1.21.1", "host_name": "Steve" }
//! ```

use std::{
    fs,
    io::ErrorKind,
    path::{Path, PathBuf},
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use anyhow::Result;
use phase_core::{Phase, SessionStatus};
use serde::Serialize;
use tauri::{AppHandle, Manager};

use crate::{
    codes::{CodeState, RoomCode, RoomCodes},
    state::AppState,
};

/// File name in the program's data folder.
const FILE: &str = "session.json";
/// Format version: readers skip a file with another number.
const SCHEMA: u32 = 1;
/// How often the state is compared with the file.
const POLL: Duration = Duration::from_secs(1);
/// An unchanged file is rewritten this often: a fresh `updated_at` means the program is alive.
const HEARTBEAT: Duration = Duration::from_secs(30);

/// What other programs may know about the session.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(tag = "role", rename_all = "snake_case")]
enum View {
    Host {
        /// Short code; `null` until it is ready.
        code: Option<String>,
        code_state: CodeState,
        /// Port of the open world on this PC: a reader checks that the room is for its world.
        port: Option<u16>,
        /// `false`: the host left the world; the room waits for it with the same code.
        world_open: bool,
        /// Players in the room, the host included.
        players: usize,
        max_players: u32,
        /// New devices waiting for the host's "Let in?" answer in the Phase window.
        waiting: usize,
    },
    Guest {
        /// `false`: the link to the host is lost and Phase is reconnecting.
        online: bool,
        /// Port of the friend's world on `127.0.0.1`.
        port: u16,
        world: String,
        game_version: Option<String>,
        host_name: Option<String>,
    },
}

#[derive(Serialize)]
struct Record<'a> {
    schema: u32,
    updated_at: u64,
    #[serde(flatten)]
    view: &'a View,
}

/// The session as other programs see it. `None`: nothing to show, there must be no file.
fn view(
    status: &SessionStatus,
    code: Option<&RoomCode>,
    waiting: usize,
    world_open: bool,
) -> Option<View> {
    if !matches!(status.phase, Phase::Running | Phase::Reconnecting) {
        return None;
    }
    if let Some(host) = &status.host {
        let code = code.filter(|c| c.session == status.id);
        return Some(View::Host {
            code: code
                .filter(|c| c.state == CodeState::Ready)
                .and_then(|c| c.code.clone()),
            code_state: code.map_or(CodeState::Pending, |c| c.state),
            port: host.game_port,
            world_open,
            players: host.guests.len() + 1,
            max_players: host.room.max_players,
            waiting: waiting + host.queued as usize,
        });
    }
    let guest = status.guest.as_ref()?;
    Some(View::Guest {
        online: status.phase == Phase::Running,
        port: guest.local_addr.rsplit_once(':')?.1.parse().ok()?,
        world: guest.motd.clone(),
        game_version: guest.game_version.clone(),
        host_name: guest.host_nickname.clone(),
    })
}

/// Whether anything listens on the port of the host's world. An unreadable port table is not a reason
/// to say that the world is closed.
async fn world_open(status: &SessionStatus) -> bool {
    let Some(port) = status.host.as_ref().and_then(|host| host.game_port) else {
        return false;
    };
    tauri::async_runtime::spawn_blocking(move || {
        phase_minecraft::lan::port_listeners(port).map_or(true, |owners| !owners.is_empty())
    })
    .await
    .unwrap_or(true)
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_millis() as u64)
}

fn save(path: &Path, view: &View, updated_at: u64) -> Result<()> {
    let record = Record {
        schema: SCHEMA,
        updated_at,
        view,
    };
    phase_tunnel::fsutil::write_atomic(path, &serde_json::to_vec_pretty(&record)?)
}

fn remove(path: &Path) {
    if let Err(err) = fs::remove_file(path)
        && err.kind() != ErrorKind::NotFound
    {
        tracing::debug!("файл сессии не удалён: {err}");
    }
}

fn path() -> Option<PathBuf> {
    phase_tunnel::identity::data_dir()
        .ok()
        .map(|dir| dir.join(FILE))
}

/// Keeps the file in step with the session until the program exits.
pub fn spawn(app: AppHandle) {
    let Some(path) = path() else {
        return;
    };
    // Left by a program that was killed.
    remove(&path);
    tauri::async_runtime::spawn(async move {
        let mut written: Option<(View, Instant)> = None;
        loop {
            let state = app.state::<AppState>();
            let current = match state.status().await {
                Some(status) => {
                    let open = world_open(&status).await;
                    let code = app.state::<RoomCodes>().current();
                    let waiting = state.approvals.pending().len();
                    view(&status, code.as_ref(), waiting, open)
                }
                None => None,
            };
            match current {
                Some(view) => {
                    let fresh = written
                        .as_ref()
                        .is_some_and(|(old, at)| *old == view && at.elapsed() < HEARTBEAT);
                    if !fresh {
                        match save(&path, &view, now_ms()) {
                            Ok(()) => written = Some((view, Instant::now())),
                            // A reader holds the file for a moment: the next pass writes it.
                            Err(err) => tracing::debug!("файл сессии не записан: {err:#}"),
                        }
                    }
                }
                None => {
                    if written.take().is_some() {
                        remove(&path);
                    }
                }
            }
            tokio::time::sleep(POLL).await;
        }
    });
}

/// The program is closing: the room is gone at once, without waiting for the file to expire.
pub fn clear() {
    if let Some(path) = path() {
        remove(&path);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::{Value, json};

    fn host() -> View {
        View::Host {
            code: Some("K7F-2QX".into()),
            code_state: CodeState::Ready,
            port: Some(51234),
            world_open: true,
            players: 2,
            max_players: 8,
            waiting: 1,
        }
    }

    fn json_of(view: &View) -> Value {
        serde_json::to_value(Record {
            schema: SCHEMA,
            updated_at: 5,
            view,
        })
        .unwrap()
    }

    #[test]
    fn the_format_other_programs_read() {
        // Phase Core parses exactly these fields (docs/contract.md there).
        assert_eq!(
            json_of(&host()),
            json!({
                "schema": 1, "updated_at": 5, "role": "host", "code": "K7F-2QX",
                "code_state": "ready", "port": 51234, "world_open": true, "players": 2,
                "max_players": 8, "waiting": 1,
            })
        );
        let guest = View::Guest {
            online: true,
            port: 25570,
            world: "Our world".into(),
            game_version: Some("1.21.1".into()),
            host_name: None,
        };
        assert_eq!(
            json_of(&guest),
            json!({
                "schema": 1, "updated_at": 5, "role": "guest", "online": true, "port": 25570,
                "world": "Our world", "game_version": "1.21.1", "host_name": null,
            })
        );
    }

    #[test]
    fn saving_replaces_the_file_and_removing_twice_is_fine() {
        let dir = std::env::temp_dir().join(format!("phase-session-{}", std::process::id()));
        let path = dir.join(FILE);
        fs::create_dir_all(&dir).unwrap();
        save(&path, &host(), 1).unwrap();
        save(&path, &host(), 2).unwrap();
        let saved: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
        assert_eq!(saved["updated_at"], 2);
        remove(&path);
        remove(&path);
        assert!(!path.exists());
        fs::remove_dir(&dir).unwrap();
    }
}
