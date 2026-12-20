# n4-syscheck

Terminal-native fleet check and live telemetry for a homelab: one Rust file, zero crates, plain SSH.

It runs your checks in parallel behind an animated braille waveform, then keeps streaming live telemetry: local CPU/RAM/GPU/NET sparklines, SSH round-trip, and one row per device with cores, GHz, threads, RAM, swap, GPU or battery, network, disk and temperature.

Built for a fleet of retired laptops, a mini PC, Android phones running Termux and whatever else answers SSH. No agents to install on the remotes: each probe is a single POSIX `sh -c` over a reused SSH ControlMaster socket.

## Build

```sh
cargo build --release
cp target/release/n4-syscheck ~/.local/bin/
# or, without cargo:
rustc --edition 2021 -O -o ~/.local/bin/n4-syscheck src/main.rs
```

Linux only (reads `/proc` and `/sys`). Optional: `nvidia-smi` for GPU stats, `adb` for the ADB check, `pw-play`/`paplay`/`aplay` for the synth sound effects.

## Configure

```sh
n4-syscheck init        # writes ~/.config/n4-syscheck/fleet.conf
$EDITOR ~/.config/n4-syscheck/fleet.conf
```

See [`fleet.example.conf`](fleet.example.conf). One line per device or check:

```
title   MY FLEET
device  laptop   127.0.0.1   22    local    workstation (local)
device  server   10.0.0.10   22    compute  always-on server
device  phone    10.0.0.20   8022  android  termux phone
http    Ollama   127.0.0.1   11434 /api/version
cmd     Tailscale tailscale status --peers=false
adb
```

- Every non-local device gets an automatic `SSH <name>` check (standby devices only with `--all`).
- The device name is passed to `ssh`, so `User`/`IdentityFile` from `~/.ssh/config` still apply. `HostName` and `Port` come from this file.
- Auth is `BatchMode=yes`: set up key-based SSH first.
- Override the path with `N4_SYSCHECK_CONFIG=/path/to/fleet.conf`.

## Use

```sh
n4-syscheck                 # animated check, then live telemetry (q to quit)
n4-syscheck monitor         # straight to live view, muted
n4-syscheck --once          # check only, no live stream
n4-syscheck --plain         # no TUI; exit code 0 = all clear
n4-syscheck --json          # machine-readable check result
n4-syscheck telemetry       # one-shot table of every device (--json too)
n4-syscheck devices         # status, SSH latency, arch, load, free RAM
n4-syscheck warm            # pre-open ControlMaster sockets
n4-syscheck ssh all uptime  # parallel command: all|active|linux|compute|android|a,b
```

Symlink it as `n4-ssh` to get `n4-ssh <target> <cmd...>` directly.

## Notes

- Remote swap on `/dev/nbd*` or `/dev/dm-*` is counted separately as `RSWAP`, handy if you lend RAM between machines over NBD.
- The TUI redraws a fixed-height viewport and shows up to 16 remote devices.
- Sound effects are generated in Rust as WAV files under `/tmp/n4-syscheck-sfx`.

## License

MIT
