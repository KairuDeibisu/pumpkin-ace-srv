//! Minecraft → Discord: Pumpkin event handlers. Each handler copies what it needs out of the event (host calls),
//! then takes the state lock for pure work, then runs queued actions.
//! (DiscordSRV: PlayerChatListener, PlayerJoinLeaveListener, PlayerDeathListener, PlayerAdvancementDoneListener.)

use crate::config::EventSpec;
use crate::discord;
use crate::state::{self, OnlinePlayer, Presence, RepeatKey, State};
use crate::text;
use crate::util;
use pumpkin_plugin_api::events::{
    EventPriority, EventRef, PlayerAdvancementDoneEvent, PlayerChatEvent, PlayerDeathEvent,
    PlayerJoinEvent, PlayerLeaveEvent, ServerCommandEvent, ServerLoadEvent,
};
use pumpkin_plugin_api::{Context, EventHandler, GameRule, Server};
use regex::Regex;
use std::time::Instant;

pub fn register(context: &Context) -> pumpkin_plugin_api::Result<()> {
    context.register_event_handler(Chat, EventPriority::Lowest, false);
    context.register_event_handler(Join, EventPriority::Lowest, false);
    context.register_event_handler(Leave, EventPriority::Lowest, false);
    context.register_event_handler(Death, EventPriority::Lowest, false);
    context.register_event_handler(Advancement, EventPriority::Lowest, false);
    context.register_event_handler(Load, EventPriority::Normal, false);
    context.register_event_handler(ConsoleCommand, EventPriority::Lowest, false);
    Ok(())
}

fn uuid_string(player: &pumpkin_plugin_api::Player) -> String {
    pumpkin_plugin_api::uuid::to_string(player.get_id())
}

struct Chat;
impl EventHandler<PlayerChatEvent> for Chat {
    async fn handle(&self, server: Server, event: EventRef<'_, PlayerChatEvent>) {
        let Ok(event) = event.get() else { return };
        if !event.cancelled {
            let name = event.player.get_name();
            let uuid = uuid_string(&event.player);
            let message = event.message.clone();
            state::with(|s| on_chat(s, &name, &uuid, &message));
            state::flush_actions(&server).await;
        }
    }
}

fn on_chat(s: &mut State, name: &str, uuid: &str, message: &str) {
    s.console_line("INFO", &format!("<{name}> {message}"));
    if !s.cfg.chat.minecraft_to_discord {
        return;
    }
    let Some(channel) = s.cfg.channel("global") else {
        return;
    };
    let mut content = text::strip(message);
    for (pattern, replacement) in &s.cfg.chat.game_filters {
        match Regex::new(pattern) {
            Ok(re) => content = re.replace_all(&content, replacement.as_str()).into_owned(),
            Err(e) => tracing::warn!("Invalid game_filters regex {pattern:?}: {e}"),
        }
    }
    let content = content.trim().to_string();
    if content.is_empty() {
        return;
    }
    let (content, mentioned) = translate_mentions(s, &content);
    let vars = [
        ("displayname", crate::bridge::escape_markdown(name)),
        ("username", crate::bridge::escape_markdown(name)),
        ("uuid", uuid.to_string()),
        ("message", content),
        ("date", util::date()),
        ("time", util::time()),
    ];
    let m2d = s.msgs.minecraft_to_discord.clone();
    if s.cfg.chat.webhook_delivery {
        let username = util::fill(
            &m2d.webhook_username,
            &[
                ("displayname", name.to_string()),
                ("username", name.to_string()),
            ],
        );
        let body = serde_json::json!({
            "content": util::truncate(&util::fill(&m2d.webhook_content, &vars), 2000),
            "allowed_mentions": discord::allowed_mentions(&mentioned),
        });
        let avatar = s.avatar_for(uuid, name, 128);
        if discord::webhook_send(s, &channel, &username, &avatar, body) {
            return;
        }
    }
    let body = serde_json::json!({
        "content": util::truncate(&util::fill(&m2d.format, &vars), 2000),
        "allowed_mentions": discord::allowed_mentions(&mentioned),
    });
    discord::send_message(s, &channel, body);
    tracing::info!("Ace SRV queued Minecraft chat for Discord");
}

/// `@name` → `<@id>` for Discord members we have seen or linked. Not for those in the game: they read it there.
fn translate_mentions(s: &State, content: &str) -> (String, Vec<String>) {
    if !s.cfg.chat.translate_mentions || !content.contains('@') {
        return (content.to_string(), Vec::new());
    }
    let mut ids = Vec::new();
    let words: Vec<String> = content
        .split(' ')
        .map(|w| {
            let Some(name) = w.strip_prefix('@') else {
                return w.to_string();
            };
            let clean: String = name
                .chars()
                .take_while(|c| c.is_alphanumeric() || *c == '_' || *c == '.')
                .collect();
            let lower = clean.to_lowercase();
            let id = s.member_ids.get(&lower).cloned().or_else(|| {
                s.links
                    .accounts
                    .iter()
                    .find(|(_, l)| {
                        l.discord_name.to_lowercase() == lower || l.name.to_lowercase() == lower
                    })
                    .map(|(id, _)| id.clone())
            });
            match id {
                Some(id) if !clean.is_empty() && in_game(s, &id) => {
                    format!("@{}{}", crate::bridge::escape_markdown(&clean), &name[clean.len()..])
                }
                Some(id) if !clean.is_empty() => {
                    ids.push(id.clone());
                    format!("<@{id}>{}", &name[clean.len()..])
                }
                _ => w.to_string(),
            }
        })
        .collect();
    ids.sort();
    ids.dedup();
    (words.join(" "), ids)
}

/// Whether a Discord member is online in the game, by linked account or by the same name.
fn in_game(s: &State, id: &str) -> bool {
    let linked = s.links.accounts.get(id).map(|link| link.uuid.as_str());
    s.online.iter().any(|player| {
        // Names of players without a Minecraft account start with a symbol, as in `+Odne_`.
        let name = player
            .name
            .trim_start_matches(|c: char| !c.is_alphanumeric() && c != '_')
            .to_lowercase();
        linked == Some(player.uuid.as_str())
            || s.member_ids.get(&name).is_some_and(|member| member == id)
    })
}

fn announce(s: &mut State, spec: EventSpec, vars: Vec<(&str, String)>) {
    if !spec.enabled {
        return;
    }
    let Some(channel) = s.cfg.channel("global") else {
        return;
    };
    let Some(body) = discord::event_body(&spec, &vars) else {
        return;
    };
    if spec.webhook.enabled {
        let name = util::fill(&spec.webhook.name, &vars);
        let avatar = util::fill(&spec.webhook.avatar_url, &vars);
        if discord::webhook_send(s, &channel, &name, &avatar, body.clone()) {
            return;
        }
    }
    discord::send_message(s, &channel, body);
}

/// A join or leave. Within half an hour the player's last message is edited to "x2", "x3" and so on.
fn announce_presence(s: &mut State, kind: Presence, name: &str, uuid: &str) {
    let spec = presence_spec(s, kind);
    if !spec.enabled {
        return;
    }
    if spec.webhook.enabled {
        // Another sender, which only its webhook can edit.
        let vars = player_vars(s, name, uuid);
        announce(s, spec, vars);
        return;
    }
    let Some(channel) = s.cfg.channel("global") else {
        return;
    };
    let key = (uuid.to_string(), kind);
    s.repeats.record(key.clone(), &channel, Instant::now());
    send_repeat(s, key, name.to_string());
}

fn presence_spec(s: &State, kind: Presence) -> EventSpec {
    match kind {
        Presence::Join => s.msgs.join.clone(),
        Presence::Leave => s.msgs.leave.clone(),
    }
}

/// Posts or edits the message until it shows the current count, one request at a time so an older count never wins.
fn send_repeat(s: &mut State, key: RepeatKey, name: String) {
    let mut spec = presence_spec(s, key.1);
    let vars = player_vars(s, &name, &key.0);
    let Some(repeat) = s.repeats.get(&key) else {
        return;
    };
    if repeat.busy || repeat.sent == repeat.count {
        return;
    }
    discord::add_count(&mut spec, repeat.count);
    let Some(body) = discord::event_body(&spec, &vars) else {
        return;
    };
    repeat.busy = true;
    repeat.sent = repeat.count;
    let serial = repeat.serial;
    let channel = repeat.channel.clone();
    let message = repeat.message.clone();
    let edited = message.is_some();
    discord::send_or_edit(s, &channel, message.as_deref(), body, move |s, response| {
        let Some(repeat) = s.repeats.get(&key).filter(|r| r.serial == serial) else {
            return;
        };
        repeat.busy = false;
        if response.ok() {
            if !edited {
                repeat.message = response
                    .json()
                    .and_then(|v| v["id"].as_str().map(String::from));
            }
        } else if edited && response.status == 404 {
            // Someone deleted it: say it again in a new one.
            repeat.message = None;
            repeat.sent = 0;
        }
        if repeat.message.is_none() && repeat.sent != 0 {
            s.repeats.remove(&key);
            return;
        }
        send_repeat(s, key, name);
    });
}

fn player_vars(s: &State, name: &str, uuid: &str) -> Vec<(&'static str, String)> {
    vec![
        ("username", crate::bridge::escape_markdown(name)),
        ("displayname", crate::bridge::escape_markdown(name)),
        ("uuid", uuid.to_string()),
        ("embedavatarurl", s.avatar_for(uuid, name, 128)),
        ("botname", s.bot_name()),
        ("botavatarurl", s.bot_avatar()),
        ("date", util::date()),
        ("time", util::time()),
    ]
}

struct Join;
impl EventHandler<PlayerJoinEvent> for Join {
    async fn handle(&self, server: Server, event: EventRef<'_, PlayerJoinEvent>) {
        let Ok(event) = event.get() else { return };
        let name = event.player.get_name();
        let uuid = uuid_string(&event.player);
        let max = server.get_max_players();
        state::with(|s| {
            s.max_players = max;
            s.online.retain(|p| p.uuid != uuid);
            s.online.push(OnlinePlayer {
                uuid: uuid.clone(),
                name: name.clone(),
            });
            let first = s.known.uuids.insert(uuid.clone());
            s.known_dirty |= first;
            s.console_line("INFO", &format!("{name} joined the game"));
            if first {
                let spec = s.msgs.first_join.clone();
                let vars = player_vars(s, &name, &uuid);
                announce(s, spec, vars);
            } else {
                announce_presence(s, Presence::Join, &name, &uuid);
            }
        });
        state::flush_actions(&server).await;
    }
}

struct Leave;
impl EventHandler<PlayerLeaveEvent> for Leave {
    async fn handle(&self, server: Server, event: EventRef<'_, PlayerLeaveEvent>) {
        let Ok(event) = event.get() else { return };
        let name = event.player.get_name();
        let uuid = uuid_string(&event.player);
        state::with(|s| {
            s.online.retain(|p| p.uuid != uuid);
            s.console_line("INFO", &format!("{name} left the game"));
            announce_presence(s, Presence::Leave, &name, &uuid);
        });
        state::flush_actions(&server).await;
    }
}

struct Death;
impl EventHandler<PlayerDeathEvent> for Death {
    async fn handle(&self, server: Server, event: EventRef<'_, PlayerDeathEvent>) {
        let Ok(event) = event.get() else { return };
        let name = event.player.get_name();
        let uuid = uuid_string(&event.player);
        let mut message = util::strip_ansi(&event.death_message.to_pretty_console())
            .trim()
            .to_string();
        if message.is_empty() {
            message = format!("{name} died");
        }
        state::with(|s| {
            s.console_line("INFO", &message);
            let spec = s.msgs.death.clone();
            let mut vars = player_vars(s, &name, &uuid);
            vars.push(("deathmessage", crate::bridge::escape_markdown(&message)));
            announce(s, spec, vars);
        });
        state::flush_actions(&server).await;
    }
}

struct Advancement;
impl EventHandler<PlayerAdvancementDoneEvent> for Advancement {
    async fn handle(&self, server: Server, event: EventRef<'_, PlayerAdvancementDoneEvent>) {
        let Ok(event) = event.get() else { return };
        let world = event.player.get_world();
        if world.get_game_rule_bool(GameRule::ShowAdvancementMessages) != Some(true) {
            return;
        }
        // recipe unlocks and hidden advancements have no display or are not announced in chat; skip those like vanilla
        let title = server
            .get_advancement(&event.advancement_id)
            .and_then(|info| info.display)
            .and_then(|d| {
                d.announce_to_chat.then(|| {
                    util::strip_ansi(&d.title.to_pretty_console())
                        .trim()
                        .to_string()
                })
            });
        let Some(title) = title.filter(|t| !t.is_empty()) else {
            return;
        };
        let name = event.player.get_name();
        let uuid = uuid_string(&event.player);
        state::with(|s| {
            s.console_line(
                "INFO",
                &format!("{name} has made the advancement [{title}]"),
            );
            let spec = s.msgs.advancement.clone();
            let mut vars = player_vars(s, &name, &uuid);
            vars.push(("advancement", crate::bridge::escape_markdown(&title)));
            announce(s, spec, vars);
        });
        state::flush_actions(&server).await;
    }
}

struct Load;
impl EventHandler<ServerLoadEvent> for Load {
    async fn handle(&self, server: Server, _event: EventRef<'_, ServerLoadEvent>) {
        // (get_sys_info would give the Pumpkin version but needs the sys.info permission; not worth the prompt)
        let max = server.get_max_players();
        state::with(|s| {
            s.max_players = max;
            startup_message(s);
        });
    }
}

pub fn startup_message(s: &mut State) {
    let Some(channel) = s.cfg.channel("global") else {
        return;
    };
    let text = s.msgs.server.startup.clone();
    discord::send_text(s, &channel, &text);
}

struct ConsoleCommand;
impl EventHandler<ServerCommandEvent> for ConsoleCommand {
    async fn handle(&self, _server: Server, event: EventRef<'_, ServerCommandEvent>) {
        let Ok(event) = event.get() else { return };
        let command = event.command.clone();
        state::with(|s| {
            s.console_line(
                "INFO",
                &format!("Console issued server command: /{command}"),
            )
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::http::{Method, Response};
    use serde_json::{Value, json};

    /// The one request that is waiting, as method, path and embed line, answered with `status`.
    fn answer(s: &mut State, status: u16) -> (String, String, String) {
        let mut waiting = s.http.take_waiting();
        assert_eq!(waiting.len(), 1);
        let mut request = waiting.remove(0);
        let body: Value = serde_json::from_slice(request.body.as_ref().unwrap()).unwrap();
        let line = body["embeds"][0]["author"]["name"].as_str().unwrap().to_string();
        let method = if matches!(request.method, Method::Patch) { "PATCH" } else { "POST" };
        let body = serde_json::to_vec(&json!({ "id": "77" })).unwrap();
        request.callback.take().unwrap()(s, Response { status, body });
        (method.into(), request.path, line)
    }

    #[test]
    fn players_in_the_game_are_not_pinged() {
        let dir = std::env::temp_dir().join(format!("ace-srv-ping-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let dir = dir.to_str().unwrap().to_string();
        let (cfg, msgs) = crate::config::load_all(&dir).unwrap();
        let mut s = State::new(dir.clone(), cfg, msgs);
        for (name, id) in [("odne_", "1"), ("odne", "1"), ("ann", "2"), ("lee", "3")] {
            s.member_ids.insert(name.into(), id.into());
        }
        s.links.accounts.insert(
            "3".into(),
            crate::linking::Link {
                uuid: "u3".into(),
                name: "LeeMC".into(),
                discord_name: "lee".into(),
            },
        );
        let say = |s: &State, text: &str| translate_mentions(s, text);
        let ping = |text: &str, id: &str| (text.to_string(), vec![id.to_string()]);
        assert_eq!(say(&s, "hi @Odne_!"), ping("hi <@1>!", "1"));
        assert_eq!(say(&s, "@LeeMC"), ping("<@3>", "3"));

        for (uuid, name) in [("u1", "+Odne_"), ("u3", "LeeMC")] {
            s.online.push(OnlinePlayer { uuid: uuid.into(), name: name.into() });
        }
        let quiet = |text: &str| (text.to_string(), Vec::new());
        assert_eq!(say(&s, "hi @Odne_!"), quiet("hi @Odne\\_!"));
        assert_eq!(say(&s, "@odne"), quiet("@odne"));
        assert_eq!(say(&s, "@LeeMC @lee"), quiet("@LeeMC @lee"));
        assert_eq!(say(&s, "@lee @ann"), ping("@lee <@2>", "2"));
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn repeated_leaves_edit_one_message() {
        let dir = std::env::temp_dir().join(format!("ace-srv-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let dir = dir.to_str().unwrap().to_string();
        let (mut cfg, msgs) = crate::config::load_all(&dir).unwrap();
        cfg.channels.insert("global".into(), "123".into());
        let mut s = State::new(dir.clone(), cfg, msgs);
        let leave = |s: &mut State| announce_presence(s, Presence::Leave, "+Odne_", "u");
        let new = "/api/v10/channels/123/messages".to_string();
        let edit = format!("{new}/77");
        let line = |suffix: &str| format!("+Odne_ left the server{suffix}");

        // Two more while the first is still on its way: one edit, straight to x3.
        leave(&mut s);
        leave(&mut s);
        leave(&mut s);
        assert_eq!(answer(&mut s, 200), ("POST".into(), new.clone(), line("")));
        assert_eq!(answer(&mut s, 200), ("PATCH".into(), edit.clone(), line(" x3")));
        assert!(s.http.take_waiting().is_empty());

        // The message was deleted: the count goes on in a new one.
        leave(&mut s);
        assert_eq!(answer(&mut s, 404), ("PATCH".into(), edit.clone(), line(" x4")));
        assert_eq!(answer(&mut s, 200), ("POST".into(), new.clone(), line(" x4")));
        leave(&mut s);
        assert_eq!(answer(&mut s, 200), ("PATCH".into(), edit, line(" x5")));

        // A join is a message of its own, and one that could not be posted is forgotten.
        announce_presence(&mut s, Presence::Join, "+Odne_", "u");
        let joined = "+Odne_ joined the server".to_string();
        assert_eq!(answer(&mut s, 403), ("POST".into(), new.clone(), joined.clone()));
        announce_presence(&mut s, Presence::Join, "+Odne_", "u");
        assert_eq!(answer(&mut s, 200), ("POST".into(), new, joined));
        std::fs::remove_dir_all(dir).unwrap();
    }
}
