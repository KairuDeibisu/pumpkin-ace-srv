## Ace SRV 0.1.11

- `/whitelist add` with `bedrock` uses the new `/bedrock whitelist add` of Pumpkin Utils 0.5.6

## Ace SRV 0.1.10

- `/whitelist add` on Discord whitelists a Java player, or an Xbox gamertag with `bedrock`, and announces it in the chat channel. Linked level 4 operators only, as for `/console`
- `/unsubscribe` on Discord removes the SMP role from whoever uses it

## Ace SRV 0.1.9

- `/discord reload` and `/discord broadcast` only show up for players who may use them

## Ace SRV 0.1.8

- The player count in the bot's status changes within seconds of a join or leave, instead of only when the status rotates

## Ace SRV 0.1.7

- Webhook chat shows the linked Discord profile picture. Players without one show their Minecraft head
- If the chat webhook is deleted, the bot posts the message and the webhook is made again

## Ace SRV 0.1.6

- `@name` in game chat no longer pings on Discord while that person is in the game

## Ace SRV 0.1.5

- Advancements follow the game rule `show_advancement_messages`
- Joins and leaves are always announced. Repeats within 30 minutes edit the player's last message to x2, x3 and so on
- Names in announcements no longer show the escape character, as in `Odne\_`
- A reply to a player's chat shows that player's name in game, not the bot's
- Pictures, videos and files show as one link to the Discord message

## Ace SRV 0.1.0

First port of DiscordSRV to Pumpkin.

- Two-way chat between Minecraft and Discord, with role colours, aliases, replies, mentions, emotes and attachments
- Join, first join, leave, death and advancement embeds, with optional webhooks showing player heads
- Server start and stop messages, live channel topics and a rotating bot status
- Console channel and `!c` commands, `playerlist`, canned responses
- Account linking by DM code, with a Linked role and link/unlink commands
- `/discord` with invite, link, unlink, linked, reload and broadcast
