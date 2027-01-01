//! Shared plugin state behind one mutex.
//!
//! Re-entrancy rule (see the Pumpkin book, "Plugin state, handles and reentrancy"): the lock is never held across a
//! Pumpkin host call, because such a call can fire an event straight back into this plugin. Code under the lock only
//! touches plain data, WASI (sockets, HTTP, files) and pushes [`Action`]s; the caller runs those after unlocking.

use crate::config::{Config, Messages};
use crate::gateway::{self, Gateway, GwEvent};
use crate::http::{Http, Response};
use crate::linking::Links;
use crate::text::Rich;
use crate::{bridge, discord, util};
use pumpkin_plugin_api::{Server, text::TextComponent};
use std::collections::{BTreeSet, HashMap};
use std::sync::{
    Mutex,
    atomic::{AtomicBool, Ordering},
};
use std::time::{Duration, Instant};

pub static STATE: Mutex<Option<State>> = Mutex::new(None);

/// Host calls queued while the lock was held.
pub enum Action {
    /// Show to every player (and optionally the console).
    Broadcast(Rich),
    /// Show to one player, by UUID string.
    Tell(String, Rich),
    /// Run as the console.
    Console(String),
    /// Run a Discord slash command only if its currently linked Minecraft account is a level 4 operator.
    ConsoleIfLinkedOp {
        command: String,
        author_id: String,
        reply: discord::InteractionReply,
        who: String,
    },
    /// Whitelist a player under the same condition, and announce it in the chat channel if that worked.
    WhitelistIfLinkedOp {
        name: String,
        command: String,
        author_id: String,
        reply: discord::InteractionReply,
        who: String,
    },
}

pub struct Role {
    pub name: String,
    pub color: u32,
    pub position: i64,
}

pub struct SelfUser {
    pub id: String,
    pub name: String,
    pub avatar_url: String,
}

pub struct PendingCode {
    pub uuid: String,
    pub name: String,
    pub expires: Instant,
}

pub struct PendingConsole {
    pub reply: discord::InteractionReply,
    pub started: Instant,
}

pub enum Timer {
    DeleteMessage { channel: String, message: String },
}

#[derive(Clone)]
pub struct OnlinePlayer {
    pub uuid: String,
    pub name: String,
}

#[derive(serde::Serialize, serde::Deserialize, Default)]
pub struct KnownPlayers {
    pub uuids: BTreeSet<String>,
}

/// Shortest time between two bot status changes. Discord limits how often a bot may send them.
const PRESENCE_GAP: Duration = Duration::from_secs(5);

/// How long a join or leave message counts repeats before the next one gets a new message.
const REPEAT_WINDOW: Duration = Duration::from_secs(30 * 60);

#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub enum Presence {
    Join,
    Leave,
}

pub type RepeatKey = (String, Presence);

/// One join or leave message in Discord and how often it happened.
pub struct Repeat {
    pub serial: u64,
    pub count: u32,
    pub channel: String,
    /// Known once Discord has answered.
    pub message: Option<String>,
    /// The count Discord was last told, or is being told right now.
    pub sent: u32,
    pub busy: bool,
    started: Instant,
}

#[derive(Default)]
pub struct Repeats {
    entries: HashMap<RepeatKey, Repeat>,
    serial: u64,
}

impl Repeats {
    /// Counts one more, in a new message when the last one is too old.
    pub fn record(&mut self, key: RepeatKey, channel: &str, now: Instant) {
        self.entries
            .retain(|_, r| now.saturating_duration_since(r.started) < REPEAT_WINDOW);
        if let Some(repeat) = self.entries.get_mut(&key) {
            repeat.count += 1;
            return;
        }
        self.serial += 1;
        self.entries.insert(
            key,
            Repeat {
                serial: self.serial,
                count: 1,
                channel: channel.to_string(),
                message: None,
                sent: 0,
                busy: false,
                started: now,
            },
        );
    }

    pub fn get(&mut self, key: &RepeatKey) -> Option<&mut Repeat> {
        self.entries.get_mut(key)
    }

    pub fn remove(&mut self, key: &RepeatKey) {
        self.entries.remove(key);
    }
}

#[cfg(test)]
mod repeat_tests {
    use super::*;

    #[test]
    fn counts_per_player_and_kind_for_thirty_minutes() {
        let start = Instant::now();
        let after = |secs| start + Duration::from_secs(secs);
        let join = ("a".to_string(), Presence::Join);
        let leave = ("a".to_string(), Presence::Leave);
        let other = ("b".to_string(), Presence::Join);
        let mut repeats = Repeats::default();
        repeats.record(join.clone(), "1", start);
        repeats.record(leave.clone(), "1", after(10));
        repeats.record(other.clone(), "1", after(20));
        repeats.record(join.clone(), "1", after(1799));
        assert_eq!(repeats.get(&join).unwrap().count, 2);
        assert_eq!(repeats.get(&leave).unwrap().count, 1);
        assert_eq!(repeats.get(&other).unwrap().count, 1);

        let old = repeats.get(&join).unwrap().serial;
        repeats.record(join.clone(), "1", after(1800));
        let new = repeats.get(&join).unwrap();
        assert_eq!(new.count, 1);
        assert_ne!(new.serial, old);
    }
}

pub struct State {
    pub cfg: Config,
    pub msgs: Messages,
    pub data: String,
    pub http: Http,
    pub gw: Gateway,
    pub me: Option<SelfUser>,
    pub guild_id: Option<String>,
    pub application_id: Option<String>,
    pub roles: HashMap<String, Role>,
    pub channel_names: HashMap<String, String>,
    /// lowercase display name or username → user id, learnt from messages, for @mentions from the game
    pub member_ids: HashMap<String, String>,
    /// channel id → (webhook id, token)
    pub webhooks: HashMap<String, (String, String)>,
    pub webhook_pending: BTreeSet<String>,
    /// Discord user id → profile picture, of linked players
    pub pictures: HashMap<String, Picture>,
    pub links: Links,
    pub codes: HashMap<String, PendingCode>,
    pub online: Vec<OnlinePlayer>,
    pub repeats: Repeats,
    pub max_players: u32,
    pub tps: f64,
    pub mspt: f64,
    pub server_version: String,
    pub known: KnownPlayers,
    pub known_dirty: bool,
    pub console_buf: Vec<String>,
    pub console_next_flush: Instant,
    pub timers: Vec<(Instant, Timer)>,
    pub actions: Vec<Action>,
    pub pending_console: HashMap<String, PendingConsole>,
    pub started: Instant,
    pub presence_index: usize,
    pub next_presence: Instant,
    /// What Discord shows now. None after a reconnect.
    pub presence_shown: Option<serde_json::Value>,
    pub presence_sent: Option<Instant>,
    pub next_topic: Instant,
    pub warned_no_token: bool,
}

/// The profile picture of a linked Discord account.
pub struct Picture {
    /// None if they have not set one.
    pub url: Option<String>,
    pub checked: Instant,
}

impl State {
    pub fn new(data: String, cfg: Config, msgs: Messages) -> Self {
        if let Err(error) = std::fs::create_dir_all(format!("{data}/console-replies")) {
            tracing::warn!("Could not create console reply folder: {error}");
        }
        let links = Links::load(&data);
        let known: KnownPlayers = util::read_json(&format!("{data}/players.json"));
        let mut http = Http::default();
        http.debug = cfg.debug;
        let mut gw = Gateway::default();
        gw.debug = cfg.debug;
        let now = Instant::now();
        State {
            cfg,
            msgs,
            data,
            http,
            gw,
            me: None,
            guild_id: None,
            application_id: None,
            roles: HashMap::new(),
            channel_names: HashMap::new(),
            member_ids: HashMap::new(),
            webhooks: HashMap::new(),
            webhook_pending: BTreeSet::new(),
            pictures: HashMap::new(),
            links,
            codes: HashMap::new(),
            online: Vec::new(),
            repeats: Repeats::default(),
            max_players: 0,
            tps: 20.0,
            mspt: 0.0,
            server_version: "Pumpkin".into(),
            known,
            known_dirty: false,
            console_buf: Vec::new(),
            console_next_flush: now,
            timers: Vec::new(),
            actions: Vec::new(),
            pending_console: HashMap::new(),
            started: now,
            presence_index: 0,
            next_presence: now + Duration::from_secs(5),
            presence_shown: None,
            presence_sent: None,
            next_topic: now + Duration::from_secs(30),
            warned_no_token: false,
        }
    }

    pub fn token(&self) -> String {
        self.cfg.bot_token.trim().to_string()
    }

    pub fn path(&self, file: &str) -> String {
        format!("{}/{file}", self.data)
    }

    pub fn bot_name(&self) -> String {
        self.me
            .as_ref()
            .map_or_else(|| "Ace SRV".into(), |m| m.name.clone())
    }

    pub fn bot_avatar(&self) -> String {
        self.me
            .as_ref()
            .map_or_else(String::new, |m| m.avatar_url.clone())
    }

    pub fn avatar_for(&self, uuid: &str, name: &str, size: u32) -> String {
        self.cfg
            .avatar_url
            .replace("{uuid}", uuid)
            .replace("{username}", name)
            .replace("{size}", &size.to_string())
    }

    /// The picture for a player's chat: their linked Discord profile picture, or else their head.
    pub fn chat_avatar(&self, uuid: &str, name: &str) -> String {
        self.links
            .by_uuid(uuid)
            .and_then(|(id, _)| self.pictures.get(&id)?.url.clone())
            .unwrap_or_else(|| self.avatar_for(uuid, name, 128))
    }

    pub fn presence_payload(&self) -> serde_json::Value {
        let statuses = &self.cfg.presence.statuses;
        let line = if statuses.is_empty() {
            "playing Minecraft".to_string()
        } else {
            statuses[self.presence_index % statuses.len()].clone()
        };
        let line = util::fill(
            &line,
            &[
                ("online", self.online.len().to_string()),
                ("max", self.max_players.to_string()),
            ],
        );
        gateway::presence(&line, &self.cfg.presence.online_status)
    }

    /// The bot status to send now, if it is due to rotate or a player joined or left.
    pub fn presence_due(&mut self, now: Instant) -> Option<serde_json::Value> {
        if !self.gw.ready {
            self.presence_shown = None;
            return None;
        }
        if !self.cfg.presence.enabled {
            return None;
        }
        if now >= self.next_presence {
            self.next_presence =
                now + Duration::from_secs(self.cfg.presence.rotate_minutes.max(1) * 60);
            self.presence_index = self.presence_index.wrapping_add(1);
        }
        if self.presence_sent.is_some_and(|at| now.duration_since(at) < PRESENCE_GAP) {
            return None;
        }
        let presence = self.presence_payload();
        if self.presence_shown.as_ref() == Some(&presence) {
            return None;
        }
        self.presence_sent = Some(now);
        self.presence_shown = Some(presence.clone());
        Some(presence)
    }

    /// Adds a line to the console channel mirror (sent in batches).
    pub fn console_line(&mut self, level: &str, line: &str) {
        if self.cfg.console_channel().is_none() {
            return;
        }
        let prefix = util::fill(
            &self.msgs.console.prefix,
            &[("time", util::time()), ("level", level.into())],
        );
        self.console_buf.push(format!("{prefix}{line}"));
    }

    fn flush_console(&mut self) {
        let Some(channel) = self.cfg.console_channel() else {
            self.console_buf.clear();
            return;
        };
        if self.console_buf.is_empty() {
            return;
        }
        let lines = std::mem::take(&mut self.console_buf);
        let fence = self.cfg.console.use_code_blocks;
        let limit = if fence { 1990 } else { 2000 };
        let mut chunk = String::new();
        let mut chunks = Vec::new();
        for line in lines {
            let line = util::truncate(&line.replace("```", "`\u{200b}``"), limit - 2);
            if chunk.len() + line.len() + 1 > limit {
                chunks.push(std::mem::take(&mut chunk));
            }
            chunk.push_str(&line);
            chunk.push('\n');
        }
        if !chunk.is_empty() {
            chunks.push(chunk);
        }
        for c in chunks {
            let content = if fence { format!("```\n{c}```") } else { c };
            crate::discord::send_text(self, &channel, &content);
        }
    }

    /// One pump step, called every tick with the lock held.
    pub fn tick(&mut self) {
        let now = Instant::now();
        if !self.cfg.has_token() {
            if !self.warned_no_token {
                tracing::warn!(
                    "Ace SRV has no bot token. Set bot_token in plugins/data/ace-srv/config.toml or ACE_SRV_BOT_TOKEN, then /discord reload."
                );
                self.warned_no_token = true;
            }
            return;
        }

        let done = self.http.pump();
        self.run_callbacks(done);

        let mut pending = std::mem::take(&mut self.pending_console);
        for (id, request) in pending.drain() {
            let path = self.path(&format!("console-replies/{id}.txt"));
            if let Ok(output) = std::fs::read_to_string(&path) {
                let _ = std::fs::remove_file(&path);
                let output = util::strip_ansi(&output);
                let reply = if output.trim().is_empty() {
                    "Command completed with no output."
                } else {
                    output.trim()
                };
                request.reply.finish(self, reply);
            } else if now.duration_since(request.started) >= Duration::from_secs(20) {
                request.reply.finish(
                    self,
                    "The command ran, but its console output could not be captured.",
                );
            } else {
                self.pending_console.insert(id, request);
            }
        }

        let presence = self.presence_payload();
        let token = self.token();
        for event in self.gw.tick(&token, &presence) {
            match event {
                GwEvent::Dispatch(t, d) => bridge::on_dispatch(self, &t, d),
                GwEvent::Fatal(why) => tracing::error!("{why}"),
            }
        }

        // timers
        if !self.timers.is_empty() {
            let (due, later): (Vec<_>, Vec<_>) = std::mem::take(&mut self.timers)
                .into_iter()
                .partition(|(at, _)| *at <= now);
            self.timers = later;
            for (_, timer) in due {
                match timer {
                    Timer::DeleteMessage { channel, message } => {
                        crate::discord::delete_message(self, &channel, &message)
                    }
                }
            }
        }

        if now >= self.console_next_flush {
            self.console_next_flush =
                now + Duration::from_secs(self.cfg.console.refresh_seconds.max(1));
            self.flush_console();
        }

        if let Some(presence) = self.presence_due(now) {
            self.gw.update_presence(presence);
        }

        if self.cfg.topic.enabled && now >= self.next_topic {
            self.next_topic = now + Duration::from_secs(self.cfg.topic.rate_minutes.max(5) * 60);
            bridge::update_topics(self, false);
        }

        if self.known_dirty {
            self.known_dirty = false;
            util::write_json(&self.path("players.json"), &self.known);
        }

        self.codes.retain(|_, c| c.expires > now);
    }

    pub fn run_callbacks(&mut self, done: Vec<(crate::http::Callback, Response)>) {
        for (cb, resp) in done {
            cb(self, resp);
        }
    }

    pub fn delete_later(&mut self, channel: &str, message: &str, secs: u64) {
        if secs > 0 {
            self.timers.push((
                Instant::now() + Duration::from_secs(secs),
                Timer::DeleteMessage {
                    channel: channel.into(),
                    message: message.into(),
                },
            ));
        }
    }
}

/// Runs `f` with the state locked; None if the plugin is not loaded.
pub fn with<R>(f: impl FnOnce(&mut State) -> R) -> Option<R> {
    let mut guard = STATE.lock().unwrap_or_else(|e| e.into_inner());
    guard.as_mut().map(f)
}

static FLUSHING: AtomicBool = AtomicBool::new(false);

struct FlushGuard;
impl Drop for FlushGuard {
    fn drop(&mut self) {
        FLUSHING.store(false, Ordering::Release);
    }
}

/// Only linked accounts that are level 4 operators in ops.json may run console commands from Discord.
fn is_linked_op(server: &Server, author_id: &str) -> bool {
    with(|s| s.links.by_discord(author_id))
        .flatten()
        .and_then(|link| pumpkin_plugin_api::uuid::parse(&link.uuid))
        .and_then(|id| server.get_op_manager().get_op(id))
        .is_some_and(|op| op.level == pumpkin_plugin_api::permission::PermissionLevel::Four)
}

/// Serializes async action batches so console capture markers cannot overlap.
pub async fn flush_actions(server: &Server) {
    if FLUSHING.swap(true, Ordering::Acquire) {
        return;
    }
    let _guard = FlushGuard;
    let (actions, to_console) = with(|s| {
        (
            std::mem::take(&mut s.actions),
            s.cfg.chat.broadcast_to_console,
        )
    })
    .unwrap_or_default();
    for action in actions {
        match action {
            Action::Broadcast(rich) => {
                for player in server.get_all_players() {
                    player.send_system_message(rich.to_component(), false);
                }
                if to_console {
                    tracing::info!("{}", rich.plain());
                }
            }
            Action::Tell(uuid, rich) => {
                if let Some(id) = pumpkin_plugin_api::uuid::parse(&uuid) {
                    if let Some(player) = server.get_player_by_uuid(id) {
                        player.send_system_message(rich.to_component(), false);
                    }
                }
            }
            Action::Console(command) => {
                server
                    .execute_command(command, pumpkin_plugin_api::server::CommandSender::Console)
                    .await;
            }
            Action::ConsoleIfLinkedOp {
                command,
                author_id,
                reply,
                who,
            } => {
                if is_linked_op(server, &author_id) {
                    with(|s| {
                        bridge::log_console_usage(s, &command, &who, &author_id);
                    });
                    let id = format!("{:016x}{:016x}", util::random_u64(), util::random_u64());
                    with(|s| {
                        s.pending_console.insert(
                            id.clone(),
                            PendingConsole {
                                reply,
                                started: Instant::now(),
                            },
                        );
                    });
                    tracing::info!("ACE_CONSOLE_BEGIN {id}");
                    server
                        .execute_command(
                            command,
                            pumpkin_plugin_api::server::CommandSender::Console,
                        )
                        .await;
                    tracing::info!("ACE_CONSOLE_END {id}");
                } else {
                    with(|s| {
                        reply.finish(s, "Only linked level 4 operators can use /console.");
                    });
                }
            }
            Action::WhitelistIfLinkedOp {
                name,
                command,
                author_id,
                reply,
                who,
            } => {
                if !is_linked_op(server, &author_id) {
                    with(|s| reply.finish(s, "Only linked level 4 operators can use /whitelist."));
                    continue;
                }
                with(|s| bridge::log_console_usage(s, &command, &who, &author_id));
                let result = server
                    .try_execute_command(
                        command,
                        pumpkin_plugin_api::server::CommandSender::Console,
                    )
                    .await;
                let name = bridge::escape_markdown(&name);
                with(|s| match result {
                    Ok(0) => reply.finish(s, &format!("**{name}** is already whitelisted.")),
                    Ok(_) => {
                        reply.finish(s, &format!("Added **{name}** to the whitelist."));
                        if let Some(channel) = s.cfg.channel("global") {
                            let text = format!(":white_check_mark: **{name}** has been whitelisted!");
                            discord::send_text(s, &channel, &text);
                        }
                    }
                    Err(failure) => {
                        let why = TextComponent::from_json(&failure.message_json)
                            .map_or(failure.message_json, |message| message.get_text());
                        reply.finish(s, &format!("Could not whitelist **{name}**: {why}"));
                    }
                });
            }
        }
    }
}
