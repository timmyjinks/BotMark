<div align="center">

[![License: MIT](https://img.shields.io/badge/License-MIT-yellow.svg)](https://opensource.org/licenses/MIT)
![Current version)](https://img.shields.io/badge/current_version-26.3%20%7C%2026.4.1-blue)

A tool to stress test Minecraft servers by simulating numerous bot connections, helping identify performance bottlenecks and stability issues.
![Screenshot_20250223_154536](https://github.com/user-attachments/assets/b1379060-e375-44dc-95a3-91f1f2fb52dd)

</div>

### How to Run

1.  **Disable Online Mode & Encryption:** Ensure that `online-mode=false` in your server's `server.properties` file. This is crucial for Botmark to connect as it simulates offline-mode clients. **(Warning: only do this in a test environment)**.
    Java bots detect the server's version with a status ping and support 26.3, 26.4 and 26.4.1. Encryption only works up to 26.3, since 26.4 replaced the RSA handshake with a key exchange BotMark doesn't implement.
2.  **Run Botmark:** Use the following command in your terminal, adjusting the arguments as needed:

    ```bash
    ./botmark --ip <ip:port> --count <bot-count> [OPTIONS]
    ```

### Command-Line Arguments

Here's a detailed breakdown of all available command-line arguments:

- **`--ip <ip:port>` (Required):**

  - The IP address and port of the Minecraft server to stress test.
  - Example: `127.0.0.1:25565` or `example.com:25565`

- **`-c, --count <bot-count>` (Optional, Default: `1`):**

  - The number of bots to simulate connecting to the server.
  - Example: `--count 50`

- **`-d, --delay <delay>` (Optional, Default: `200`):**
  - The delay (in milliseconds) between each bot connection.
  - Example: `--delay 100` (100 milliseconds delay)

- **`-t, --timeout <delay>` (Optional, Default: `5000`):**
  - The timeout (in milliseconds) for each bot connection.
  - Example: `--delay 500` (500 milliseconds delay)
  
- **`--bedrock` (Optional, Default: `false`):**
  - Connect Bedrock Edition bots over NetherNet WebRTC (targeting Pumpkin Bedrock servers).
  - Example: `./botmark --ip 127.0.0.1:19132 --bedrock --count 50`

- **`--enable_spam_message <false/true>` (Optional, Default: `true`):**
  - Enable periodic chat spam messages.
  - Example: `--enable_spam_message true`

- **`--spam_message "<message>"` (Optional, Default: `Please do not spam!`):**
  - Will send a Chat message with the specified `spam_message_delay`.
  - Example: `--spam_message "Hello, I'm a Robot"`

- **`--spam_message_delay_min <delay>` (Optional, Default: `150`):**
  - The minimal delay (in milliseconds) between spam message.
  - Example: `--spam_message_delay_min 100` (100 milliseconds delay)
- **`--spam_message_delay_max <delay>` (Optional, Default: `250`):**
  - The maximal delay (in milliseconds) between spam message.
  - Example: `--spam_message_delay_max 250` (250 milliseconds delay)
- **`--enable_rotation <false/true>` (Optional, Default: `true`):**
  - Enable random head rotations.
  - Example: `--enable_rotation true`
- **`--enable_swing <false/true>` (Optional, Default: `true`):**
  - Enable random arm swings.
  - Example: `--enable_swing true`
- **`--enable_movement <false/true>` (Optional, Default: `true`):**
  - Enable random bot movement and walking.
  - Example: `--enable_movement true`
- **`--enable_jumping <false/true>` (Optional, Default: `true`):**
  - Enable jumping while moving.
  - Example: `--enable_jumping true`
- **`--enable_physics <false/true>` (Optional, Default: `true`):**
  - Enable physics simulation (gravity, friction, inertia, server knockback).
  - Example: `--enable_physics true`- **`--behavior <random/colony>` (Optional, Default: `random`):**
  - What bots do once they join. `random` walks, looks around and swings at random, as set by the flags above.
  - `colony` makes the bots work together on a town, like a life simulation: they find trees, chop them down in survival (taking as long as a player would), pick up the logs and build log houses around where the first bot spawned. Houses are laid out on level ground, nearest the town square first, and the town grows as long as there is wood. The random movement, rotation and swing flags are ignored, physics is always on, and a summary of the colony is logged every 10 seconds. Java only; works best with bots in survival mode.

    **Roles:** Bots take on specialized roles to build and maintain the colony. Each bot starts as a lumberjack, then may switch to other roles based on the colony's needs:
    - **Lumberjack:** Chops down trees and brings logs home for building materials.
    - **Miner:** Digs down through stone blocks in the quarry to collect cobblestone.
    - **Farmer:** Tills, plants and harvests wheat, collects seeds from grass, and levels and waters new farm plots. Once the farm has plots, each farmer carries a hoe and a bucket (about one farmer a plot, at most a fifth of the bots).
    - **Crafter:** Makes tools and building materials at the crafting table.
    - **Builder:** Builds houses, workshops, storage huts, and fences around the colony.
    - **Hauler:** Carries goods from drop-off chests (depots near the quarry and farm) to the town-square stockpile (assigned once 8+ bots and a drop-off chest exist; count is n/8).

    **Infrastructure:** The colony builds and maintains a town square at the first bot's spawn point, containing a stockpile (crafting table next to square chests) and drop-off chests. Buildings are timber-framed on a 5x5 grid: each is two grid cells by two (9x9), with an upright log post every four blocks, a cobblestone footing and plank walls between the posts, a log beam along the top of each wall, a window in the middle of each three-wide bay, and a gabled stair roof whose gable ends carry the middle posts up to a log ridge. Building sites sit 12 blocks apart, so every building lines up on the same grid. The town starts with 6 rings of sites round its square; when none of them has room left, it adds another ring (up to 20, about 240 blocks out) and the lumberjacks look for trees beyond it. Each building is made of one wood: oak when the town has enough of it, otherwise the wood it has most of. Once its first wooden block is placed, only that wood is used for its logs, planks, stairs and door, and lumberjacks fell trees of that wood first when it runs short. Building types include Houses, Workshops (with windows the full width of each bay and 2 crafting tables for recipes), Storage huts (with 6 chests that join the stockpile), and a fence around the farm. Houses begun by earlier versions are finished in their original 7x7 cottage layout. Drop-off chests allow workers to deposit goods nearby (within 24 blocks) instead of traveling all the way to the stockpile; haulers periodically ferry these goods to the main stockpile.

    **Farm:** The town starts with a small field on the shore of natural water within 40 blocks, preferring shores with room to grow. The farm is sized for the most bots the town has had: one 9x9 plot (80 crops round a block of water) for every 5 bots, rounded up. It grows a step at a time, only once what's there is planted, and never shrinks, also across restarts. Until there's a bucket the shore field itself grows along the water. The first bucket comes before any iron pickaxe, and after that buckets and pickaxes take turns; with one, farmers lay out plots at the edge of town, ten blocks apart so neighbours share a fence line. Ground up to a block off level is shaved and filled with dirt (at most 20 blocks a plot); steeper, wooded or wet sites are passed over. Water is fetched from up to 96 blocks away, from where it refills if possible; with none in reach the town stays with its first field. The fence is planned again each time the farm grows, and old posts in the way are taken down. Once there are 8 loaves (or the wheat for them) per bot, and at least 32, ripe wheat is left standing until it's needed.

    **Logging:** Every 10 seconds, a `Colony:` summary line is logged showing: bot count and role breakdown; stockpile size (number of chests and free slots), and key materials (logs, planks, stairs, cobble, wheat, bread); trees felled, blocks mined, and crops harvested; crafted items; number of houses built; and current building progress (e.g., `building #1 5/12`). Set `RUST_LOG=debug` to see per-bot activity lines every few seconds (role, inventory, and current task).

  - Example: `./botmark --ip 127.0.0.1:25565 --count 25 --behavior colony --enable_spam_message false`
- **`--ui <address>` (Optional, colony behavior only):**
  - Serves a control panel in your browser at this address. It shows a live map of the colony with every bot and building; each bot's role, task, position, food and inventory; the stockpile; and building progress.
  - From the panel you can pin a bot to a role (the planner then leaves it alone; pick "auto" to hand it back), set how many bots each role should have, and reorder role priority (roles higher up are filled first when there aren't enough bots for every target). Lumberjacks are always whoever is left over.
  - Bind to `127.0.0.1` unless you trust your network: the panel has no login.
  - Example: `./botmark --ip 127.0.0.1:25565 --count 25 --behavior colony --ui 127.0.0.1:8080`, then open http://127.0.0.1:8080/
- **`--colony-log <path>` (Optional, Default: `colony-log.jsonl`, colony behavior only):**
  - Appends the colony's history to this file, one JSON object per line, so it survives restarts: when BotMark starts and stops, the colony being founded, chests placed, quarries and fields laid out or extended, buildings laid out and finished, and a summary every minute (bots, average food, stockpile, trees felled, blocks mined, crops harvested, crafted items, building progress). Roles aren't recorded, since they change from moment to moment. The control panel shows the latest events, from earlier runs too. `off` keeps no log.
  - It's a record, not a save file: a restarted colony doesn't load its state from it.
  - Example: `jq -c 'select(.type == "summary") | [.time, .stats]' colony-log.jsonl`
