# Demo videos

Scripted, repeatable demo videos of RustPi on a Raspberry Pi 3. Each scene in `scenes/` is a
plain-text script; `cargo xtask demo` plays it on the board at a human pace while recording,
so re-recording after a change gives the same video.

## Recording

The board must run a build with remote input (debug only: its capture and input server has no
authentication), for example over JTAG:

```sh
cargo xtask rpi3-jtag boot --system --remote-input --cmdline "bt=on"
```

Then, with the board's address:

```sh
cargo xtask demo --pi 192.168.68.111 all            # every scene into target/demo/NAME.mp4
cargo xtask demo --pi 192.168.68.111 02-devices     # one scene
cargo xtask demo stitch                             # all recorded scenes -> target/demo/walkthrough.mp4
cargo xtask demo --list
```

Scenes that use SSH (`07-dev-ssh`, `ssh` lines) need the board's SSH server on (Settings ->
Remote Login) with your key authorized; `--ssh-key FILE` (default `~/.ssh/id_ed25519_rustpi`)
and `--ssh-opt OPT` (repeatable, e.g. `--ssh-opt -o --ssh-opt HostKeyAlias=NAME`) pass on to it.
The developer scenes run their commands on this machine: `08-dev-jtag` needs the JTAG adapter.
Scenes assume a 1920x1080 desktop at 100 % scale, the dark theme and the board's default apps.

## Scenes

| Scene | What it shows | How |
|---|---|---|
| `01-walkthrough` | launcher, About, Files + Editor side by side, calendar, Calculator, light/dark theme, System Monitor from the panel | board screen |
| `02-devices` | Settings Network and Bluetooth; `hwinfo`, `ifconfig`, `wifi`, `bt`, time from NTP, `df`, `ping`, HTTPS | board screen |
| `03-commands` | the shell, `/bin`, `htop`, text tools, `tar`, `web`, `bench` | board screen |
| `04-display` | 1280x720 and back, 150 % scale and back | board screen |
| `05-dev-input` | `cargo xtask input` driving the board | terminal beside the board |
| `06-dev-capture` | `cargo xtask capture` screenshots and video, the demo scripts | terminal |
| `07-dev-ssh` | SSH into the board | terminal beside Settings -> Remote Login |
| `08-dev-jtag` | JTAG: cores, kernel log, registers, gdb | terminal |
| `09-media` | two 1080p videos in windows, the System Monitor's CPU and memory below | board screen (videos at ~5 pictures/s in the recording, no sound) |

Filmed by camera instead: power-on and boot (logo, animation), full-screen video playback with
sound, benchmarks, the FT232H wiring.

## Scene language

One directive per line, `#` comments:

- input commands, played on the board: `move X Y`, `glide X Y [MS]` (smooth), `click [BUTTON]`,
  `doubleclick`, `drag X1 Y1 X2 Y2`, `scroll N`, `type TEXT`, `key KEYS` (`alt+f4`, `super+up`,
  `ctrl+=`...), `pace MS` (typing speed), `sleep MS` (see `cargo xtask input --help`);
- `clean`: close every window (Escape, Alt+F4), pointer in the middle;
- `record`: start filming the board (what comes before is setup); `stop` or the end stops it;
- `shot NAME`: a screenshot `target/demo/SCENE-NAME.png` (for checking a scene);
- `ssh COMMAND`: run a command on the board (preparing files);
- `pause MS`: wait;
- `term`: film a terminal on this machine instead (drawn by RustPi's own terminal renderer);
  `term split`: the same beside the board's screen; then `$ COMMAND` types COMMAND, runs it here
  and shows its output. Commands see `$PI` (the board's address) and an `ssh` that carries the
  scene's key and options.

Coordinates are screen pixels at 1920x1080; `shot` lines and `cargo xtask capture --pi HOST
--png F.png` help find them.
