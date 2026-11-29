# mc-panel

A local web panel for running Fabric Minecraft servers on Linux. Each server has its own
Minecraft version, settings, mods and ports. Bedrock players (tablet, phone, console) join
through Geyser and Floodgate. Java players on other versions join through ViaFabric and
ViaBackwards.

## Run

```sh
cargo run --release
# open http://127.0.0.1:8765
```

| Env var          | Default | Purpose                                  |
|------------------|---------|------------------------------------------|
| `MC_PANEL_DATA`  | `./data`| Servers live in `data/servers/<id>/`, backups in `data/backups/<id>/` |
| `MC_PANEL_PORT`  | `8765`  | Panel port (always bound to 127.0.0.1)   |

Ctrl+C on the panel stops every running server cleanly (`stop` command, then waits).

## What it does

- **Create** a server: pick a name, Minecraft version, memory and mod bundles, enter your Java
  name (whitelisted and op before the first start), and accept the EULA. New servers start with
  difficulty normal, spawn protection off and the whitelist on. With Geyser they also get
  `allow-flight=true` and `enforce-secure-profile=false`, which stop Bedrock players from being
  kicked for flying or for unsigned chat.
- **Players** tab: whitelist Java names or Bedrock gamertags, and op or deop them. It works while
  the server is stopped (edits the JSON files) or running (reload or command).
- **Start** downloads the Fabric server launcher and every managed mod (the newest Modrinth
  build for that version, plus required dependencies) whenever the version or mod list
  changed. Client-only dependencies such as Sodium are skipped automatically.
- **Java** is picked automatically: 21 for 1.20.5 to 1.21.x, 25+ for 26.x. Prism's bundled
  runtimes are detected too. You can override this per server.
- **Version change** backs up the world first (worlds cannot be downgraded).
- **Settings**: render and simulation distance, difficulty, gamemode, seed, whitelist and
  more, plus every other `server.properties` key.
- **Console** with live log and command input. **Backup** saves a `tar.gz` of the world
  (it runs `save-off` and `save-all` first if the server is running).
  The **Backups** tab lists them with size and date.
- **Play** launches the chosen Prism instance straight into the server
  (`prismlauncher --launch <inst> --server 127.0.0.1:<port>`).

Jars you drop into `mods/` by hand are left alone. The panel only replaces the ones it
installed (listed in `mods/.panel-managed.json`).

## Bundles

| Bundle             | Server mods                         | Client needs                     |
|--------------------|-------------------------------------|----------------------------------|
| Bedrock crossplay  | geyser, floodgate                   | Bedrock: nothing                 |
| Multi-version Java | viafabric, viabackwards             | nothing                          |
| Voxy LODs          | voxy-server-side, chunky            | voxy + **voxy-server-side**      |
| Performance        | lithium, ferrite-core, c2me-fabric, scalablelux | nothing              |
| Admin tools        | spark, ledger                       | nothing                          |
| Skins and chat     | skinrestorer, no-chat-reports       | nothing                          |

- **spark**: `/spark tps`, `/spark profiler start` finds lag sources.
- **Ledger**: logs block changes and container access. `/ledger inspect`, `/ledger rollback`.
- **SkinRestorer**: `/skin set <name|url>`. Online mode keeps real skins, and Floodgate still sends
  Bedrock skins to Java players.
- **No Chat Reports**: strips chat signatures server-side, so Bedrock and ViaFabric clients on
  older versions never get chat validation kicks.

Left out on purpose: Krypton (rewrites the network pipeline Geyser and ViaFabric hook into),
ServerCore and Alternate Current (change mob and redstone behaviour), ModernFix (no 26.3 build).

Voxy SeedGen is client-only: it reads the seed from a world you host yourself. It cannot run
on a dedicated server, so the panel uses Voxy Server Side for that. Pre-generate terrain so
LODs exist: `chunky radius 3000`, then `chunky start`.

## Letting players in

Your firewall (firewalld) blocks the ports by default. Open them once for each server. Geyser
uses NetherNet now, which needs the Bedrock port on **both TCP and UDP** (TCP carries signaling):

```sh
sudo firewall-cmd --permanent --add-port=25565/tcp --add-port=19132/tcp --add-port=19132/udp
sudo firewall-cmd --reload
```

The Players tab lists the exact addresses, including your public IP.

- **Java on your LAN**: connect to `<LAN IP>:25565` (shown in the panel header).
- **Bedrock on your LAN**: Servers → Add Server → address `<LAN IP>`, port `19132`.
  Bedrock players sign in with their own Microsoft account. Their names show up as `.Name`.
  Whitelist them in the Players tab (Bedrock). A gamertag that has never joined any Geyser
  server is unknown to GeyserMC: let them try once (they get kicked), then add them.
  Bedrock clients need 26.40 or newer and ask to "trust" the server on first join (plain HTTP
  signaling). Accept it, or set up a domain with HTTPS
  (https://geysermc.org/wiki/geyser/nethernet-https/).
- **Over the internet**: forward TCP 25565 and TCP+UDP 19132 on your router to this PC's LAN IP.
  Friends use your public IP. Behind CGNAT or without router access, use a playit.gg tunnel
  (Bedrock over playit needs its NetherNet tunnel type and Geyser's `nxs` signaling mode).

The Geyser port is written to `config/Geyser-Fabric/config.yml` before each start, so
several crossplay servers can run at the same time on different Bedrock ports.

## License

mc-panel is free software under the [GNU General Public License v3.0](LICENSE). The
Minecraft server, Fabric, Geyser, Floodgate and the other mods the panel downloads are
separate projects with their own licenses.
