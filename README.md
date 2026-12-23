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
  - Example: `./botmark --ip 127.0.0.1:25565 --count 25 --behavior colony --enable_spam_message false`
