//! Discord REST calls (API v10) built on the non-blocking HTTP client, plus embed building.
//! (DiscordSRV: DiscordUtil, WebhookUtil and the JDA REST layer.)

use crate::config::EventSpec;
use crate::http::{Method, Request, Response};
use crate::state::{Action, Picture, State};
use crate::util;
use serde_json::{Value, json};
use std::time::{Duration, Instant};

const API: &str = "/api/v10";

fn bot(state: &State, method: Method, path: String) -> Request {
    Request::new(method, format!("{API}{path}")).auth(&state.token())
}

pub fn register_slash_commands(state: &mut State, application: &str, guild: &str) {
    let path = format!("/applications/{application}/guilds/{guild}/commands");
    let commands = [
        json!({ "type": 1, "name": "ip", "description": "Show the Minecraft server address" }),
        json!({ "type": 1, "name": "list", "description": "List the online Minecraft players" }),
        json!({
            "type": 1,
            "name": "console",
            "description": "Run a Minecraft console command (linked level 4 operators only)",
            "options": [{
                "type": 3,
                "name": "command",
                "description": "Minecraft console command to run",
                "required": true
            }]
        }),
        json!({ "type": 1, "name": "unsubscribe", "description": "Remove the SMP role from yourself" }),
        json!({
            "type": 1,
            "name": "whitelist",
            "description": "Manage the Minecraft whitelist (linked level 4 operators only)",
            "options": [{
                "type": 1,
                "name": "add",
                "description": "Add a player to the whitelist",
                "options": [
                    {
                        "type": 3,
                        "name": "name",
                        "description": "Java username, or Xbox gamertag with bedrock",
                        "required": true
                    },
                    {
                        "type": 5,
                        "name": "bedrock",
                        "description": "The player is on Bedrock, so name is an Xbox gamertag"
                    }
                ]
            }]
        }),
    ];
    for command in commands {
        // POST updates our named commands without removing any other guild commands.
        let request = bot(state, Method::Post, path.clone()).json(&command);
        state.http.send(request);
    }
}

#[derive(Clone)]
pub struct InteractionReply {
    pub application: String,
    pub token: String,
}

impl InteractionReply {
    fn callback(&self, id: &str) -> Request {
        Request::new(
            Method::Post,
            format!("{API}/interactions/{id}/{}/callback", self.token),
        )
    }

    fn message(content: &str) -> Value {
        json!({ "content": util::truncate(content, 2000), "allowed_mentions": allowed_mentions(&[]) })
    }

    pub fn respond(&self, state: &mut State, id: &str, content: &str) {
        let mut data = Self::message(content);
        data["flags"] = json!(64);
        state
            .http
            .send(self.callback(id).json(&json!({ "type": 4, "data": data })));
    }

    pub fn defer(&self, state: &mut State, id: &str, action: Action) {
        self.defer_then(state, id, move |state| state.actions.push(action));
    }

    /// Runs `then` once Discord knows that the answer will take a moment.
    fn defer_then(&self, state: &mut State, id: &str, then: impl FnOnce(&mut State) + Send + 'static) {
        let request = self
            .callback(id)
            .json(&json!({ "type": 5, "data": { "flags": 64 } }))
            .then(move |state, response| {
                if response.ok() {
                    then(state);
                }
            });
        state.http.send(request);
    }

    pub fn finish(&self, state: &mut State, content: &str) {
        let path = format!(
            "{API}/webhooks/{}/{}/messages/@original",
            self.application, self.token
        );
        state
            .http
            .send(Request::new(Method::Patch, path).json(&Self::message(content)));
    }
}

/// Never ping @everyone/@here or roles from relayed text; users only when explicitly listed.
pub fn allowed_mentions(users: &[String]) -> Value {
    json!({ "parse": [], "users": users })
}

pub fn send_message(state: &mut State, channel: &str, body: Value) {
    let req = bot(state, Method::Post, format!("/channels/{channel}/messages")).json(&body);
    state.http.send(req);
}

pub fn send_message_then(
    state: &mut State,
    channel: &str,
    body: Value,
    then: impl FnOnce(&mut State, Option<String>) + Send + 'static,
) {
    let req = bot(state, Method::Post, format!("/channels/{channel}/messages"))
        .json(&body)
        .then(move |s, resp| {
            then(
                s,
                resp.json().and_then(|v| v["id"].as_str().map(String::from)),
            )
        });
    state.http.send(req);
}

/// Edits `message`, or posts a new one without it.
pub fn send_or_edit(
    state: &mut State,
    channel: &str,
    message: Option<&str>,
    body: Value,
    then: impl FnOnce(&mut State, Response) + Send + 'static,
) {
    let (method, path) = match message {
        Some(id) => (Method::Patch, format!("/channels/{channel}/messages/{id}")),
        None => (Method::Post, format!("/channels/{channel}/messages")),
    };
    let req = bot(state, method, path).json(&body).then(then);
    state.http.send(req);
}

pub fn send_text(state: &mut State, channel: &str, content: &str) {
    if content.trim().is_empty() {
        return;
    }
    let body = json!({ "content": util::truncate(content, 2000), "allowed_mentions": allowed_mentions(&[]) });
    send_message(state, channel, body);
}

pub fn reply(state: &mut State, channel: &str, message_id: &str, content: &str) {
    let body = json!({
        "content": util::truncate(content, 2000),
        "allowed_mentions": allowed_mentions(&[]),
        "message_reference": { "message_id": message_id, "fail_if_not_exists": false },
    });
    send_message(state, channel, body);
}

pub fn delete_message(state: &mut State, channel: &str, message: &str) {
    let req = bot(
        state,
        Method::Delete,
        format!("/channels/{channel}/messages/{message}"),
    );
    state.http.send(req);
}

pub fn react(state: &mut State, channel: &str, message: &str, emoji: &str) {
    let req = bot(
        state,
        Method::Put,
        format!(
            "/channels/{channel}/messages/{message}/reactions/{}/@me",
            util::url_encode(emoji)
        ),
    );
    state.http.send(req);
}

pub fn set_topic(state: &mut State, channel: &str, topic: &str) {
    let req = bot(state, Method::Patch, format!("/channels/{channel}"))
        .json(&json!({ "topic": util::truncate(topic, 1024) }));
    state.http.send(req);
}

pub fn set_role(state: &mut State, user: &str, role_id: &str, add: bool) {
    let Some(guild) = state.guild_id.clone() else {
        return;
    };
    let method = if add { Method::Put } else { Method::Delete };
    let req = bot(
        state,
        method,
        format!("/guilds/{guild}/members/{user}/roles/{role_id}"),
    );
    state.http.send(req);
}

/// Takes the SMP role from who used the slash command `id`.
pub fn take_smp_role(
    state: &mut State,
    reply: InteractionReply,
    id: &str,
    guild: &str,
    user: &str,
    role: &str,
) {
    let path = format!("/guilds/{guild}/members/{user}/roles/{role}");
    reply.clone().defer_then(state, id, move |state| {
        let request = bot(state, Method::Delete, path).then(move |state, response| {
            let message = if response.ok() {
                "You no longer have the SMP role."
            } else {
                "Could not remove the SMP role. Please try again later."
            };
            reply.finish(state, message);
        });
        state.http.send(request);
    });
}

pub fn role_id_by_name(state: &State, name: &str) -> Option<String> {
    state
        .roles
        .iter()
        .find(|(_, r)| r.name.eq_ignore_ascii_case(name))
        .map(|(id, _)| id.clone())
}

/// Makes sure we have a webhook named "Ace SRV" in `channel` (needs Manage Webhooks), creating it if missing.
pub fn ensure_webhook(state: &mut State, channel: &str) {
    if state.webhooks.contains_key(channel) || !state.webhook_pending.insert(channel.to_string()) {
        return;
    }
    let ch = channel.to_string();
    let req = bot(state, Method::Get, format!("/channels/{channel}/webhooks")).then(move |s, resp| {
        let me = s.me.as_ref().map(|m| m.id.clone()).unwrap_or_default();
        let existing = resp.json().and_then(|v| {
            v.as_array()?.iter().find_map(|w| {
                let ours = w["name"].as_str() == Some("Ace SRV") && w["user"]["id"].as_str() == Some(me.as_str());
                let token = w["token"].as_str()?;
                ours.then(|| (w["id"].as_str().unwrap_or_default().to_string(), token.to_string()))
            })
        });
        if let Some(hook) = existing {
            s.webhook_pending.remove(&ch);
            s.webhooks.insert(ch, hook);
            return;
        }
        if !resp.ok() {
            s.webhook_pending.remove(&ch);
            tracing::warn!("Ace SRV cannot read webhooks in channel {ch}; give the bot Manage Webhooks or turn webhook delivery off");
            return;
        }
        let ch2 = ch.clone();
        let create = bot(s, Method::Post, format!("/channels/{ch}/webhooks")).json(&json!({ "name": "Ace SRV" })).then(move |s, resp| {
            s.webhook_pending.remove(&ch2);
            if let Some(v) = resp.json() {
                if let (Some(id), Some(token)) = (v["id"].as_str(), v["token"].as_str()) {
                    s.webhooks.insert(ch2, (id.to_string(), token.to_string()));
                }
            }
        });
        s.http.send(create);
    });
    state.http.send(req);
}

const PICTURE_AGE: Duration = Duration::from_secs(10 * 60);

/// The picture a member shows in `guild`: the one for that server, or their usual one. None if they have not set one.
fn picture_url(guild: Option<&str>, id: &str, member: &Value, user: &Value) -> Option<String> {
    const CDN: &str = "https://cdn.discordapp.com";
    if let (Some(guild), Some(hash)) = (guild, member["avatar"].as_str()) {
        return Some(format!("{CDN}/guilds/{guild}/users/{id}/avatars/{hash}.png?size=128"));
    }
    let hash = user["avatar"].as_str()?;
    Some(format!("{CDN}/avatars/{id}/{hash}.png?size=128"))
}

/// Remembers the picture of a linked account.
pub fn learn_picture(state: &mut State, id: &str, member: &Value, user: &Value) {
    if state.links.accounts.contains_key(id) {
        let url = picture_url(state.guild_id.as_deref(), id, member, user);
        state.pictures.insert(id.into(), Picture { url, checked: Instant::now() });
    }
}

/// Asks Discord for the picture of a linked player, unless that was done a moment ago.
pub fn refresh_picture(state: &mut State, uuid: &str) {
    let Some((id, _)) = state.links.by_uuid(uuid) else {
        return;
    };
    let Some(guild) = state.guild_id.clone().filter(|_| state.cfg.chat.webhook_delivery) else {
        return;
    };
    if state.pictures.get(&id).is_some_and(|p| p.checked.elapsed() < PICTURE_AGE) {
        return;
    }
    // Until the answer is here the last known picture is used, and nothing asks again.
    let url = state.pictures.remove(&id).and_then(|p| p.url);
    state.pictures.insert(id.clone(), Picture { url, checked: Instant::now() });
    let req = bot(state, Method::Get, format!("/guilds/{guild}/members/{id}")).then(move |s, resp| {
        if resp.ok() {
            if let Some(member) = resp.json() {
                learn_picture(s, &id, &member, &member["user"]);
            }
        } else if resp.status == 404 {
            // No longer in the Discord server.
            learn_picture(s, &id, &Value::Null, &Value::Null);
        }
    });
    state.http.send(req);
}

/// Posts through the channel's webhook if there is one; returns false when the caller should fall back to the bot.
/// The bot posts `fallback` if Discord refuses the webhook message, for example because the webhook was deleted.
pub fn webhook_send(
    state: &mut State,
    channel: &str,
    username: &str,
    avatar: &str,
    mut body: Value,
    fallback: Value,
) -> bool {
    let Some((id, token)) = state.webhooks.get(channel).cloned() else {
        ensure_webhook(state, channel);
        return false;
    };
    // Discord rejects webhook names containing "discord" and names over 80 characters
    let mut name = util::truncate(username, 80)
        .replace("discord", "dіscord")
        .replace("Discord", "Dіscord");
    if name.trim().is_empty() {
        name = "Player".into();
    }
    body["username"] = Value::from(name);
    if !avatar.is_empty() {
        body["avatar_url"] = Value::from(avatar);
    }
    let ch = channel.to_string();
    let req = Request::new(Method::Post, format!("{API}/webhooks/{id}/{token}"))
        .json(&body)
        .then(move |s, resp| {
            if matches!(resp.status, 401 | 404) && s.webhooks.get(&ch).is_some_and(|(ours, _)| *ours == id) {
                s.webhooks.remove(&ch);
            }
            if (400..500).contains(&resp.status) && resp.status != 429 {
                send_message(s, &ch, fallback);
            }
        });
    state.http.send(req);
    true
}

fn hex_color(s: &str) -> Option<u32> {
    u32::from_str_radix(s.trim().trim_start_matches('#'), 16).ok()
}

fn set_if(obj: &mut Value, key: &str, value: String) {
    if !value.trim().is_empty() {
        obj[key] = Value::from(value);
    }
}

/// Adds "x2", "x3" and so on to the line that says what happened.
pub fn add_count(spec: &mut EventSpec, count: u32) {
    if count < 2 {
        return;
    }
    let line = if spec.embed.enabled && !spec.embed.author_name.trim().is_empty() {
        &mut spec.embed.author_name
    } else {
        &mut spec.content
    };
    line.push_str(&format!(" x{count}"));
}

/// Builds the message body for an announcement, or None if it would be empty.
pub fn event_body(spec: &EventSpec, vars: &[(&str, String)]) -> Option<Value> {
    let f = |s: &str| util::fill(s, vars);
    // Discord shows markdown as typed in an embed's author and footer, so nothing is escaped there.
    let raw: Vec<(&str, String)> = vars
        .iter()
        .map(|(k, v)| (*k, crate::bridge::unescape_markdown(v)))
        .collect();
    let plain = |s: &str| util::fill(s, &raw);
    let mut body = json!({ "allowed_mentions": allowed_mentions(&[]) });
    let content = f(&spec.content);
    let mut has = false;
    if !content.trim().is_empty() {
        body["content"] = Value::from(util::truncate(&content, 2000));
        has = true;
    }
    let e = &spec.embed;
    if e.enabled {
        let mut embed = json!({});
        if let Some(c) = hex_color(&e.color) {
            embed["color"] = Value::from(c);
        }
        let author_name = plain(&e.author_name);
        if !author_name.trim().is_empty() {
            let mut author = json!({ "name": util::truncate(&author_name, 256) });
            set_if(&mut author, "icon_url", f(&e.author_image));
            set_if(&mut author, "url", f(&e.author_url));
            embed["author"] = author;
        }
        set_if(&mut embed, "title", util::truncate(&f(&e.title), 256));
        set_if(&mut embed, "url", f(&e.title_url));
        set_if(
            &mut embed,
            "description",
            util::truncate(&f(&e.description), 4096),
        );
        let thumb = f(&e.thumbnail);
        if !thumb.trim().is_empty() {
            embed["thumbnail"] = json!({ "url": thumb });
        }
        let image = f(&e.image);
        if !image.trim().is_empty() {
            embed["image"] = json!({ "url": image });
        }
        let footer = plain(&e.footer_text);
        if !footer.trim().is_empty() {
            let mut foot = json!({ "text": util::truncate(&footer, 2048) });
            set_if(&mut foot, "icon_url", f(&e.footer_icon));
            embed["footer"] = foot;
        }
        if e.timestamp {
            embed["timestamp"] = Value::from(util::iso8601());
        }
        if embed
            .as_object()
            .is_some_and(|o| o.keys().any(|k| k != "color"))
        {
            body["embeds"] = json!([embed]);
            has = true;
        }
    }
    has.then_some(body)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_are_escaped_only_where_discord_reads_markdown() {
        let msgs: crate::config::Messages = toml::from_str(crate::config::DEFAULT_MESSAGES).unwrap();
        let mut spec = msgs.leave;
        spec.content = "%username%".into();
        add_count(&mut spec, 1);
        add_count(&mut spec, 3);
        let vars = [("username", crate::bridge::escape_markdown("+Odne_"))];
        let body = event_body(&spec, &vars).unwrap();
        assert_eq!(body["content"], "+Odne\\_");
        assert_eq!(body["embeds"][0]["author"]["name"], "+Odne_ left the server x3");
    }
}
