# desk-bike

Records casual pedaling on an under-desk exercise bike from a Bluetooth LE
cadence sensor, and shows it live on a status bar.

It is made for light pedaling while working, not for training: there is no
power meter, no app to keep open and nothing to start or stop. Pedal and it is
recorded; stop and the session is saved.

Tested with an Alinco Aero Magnetic Bike Mini and a CYCPLUS C3 in cadence mode
on Linux (BlueZ). Any sensor that implements the standard Cycling Speed and
Cadence service (0x1816) with crank data should work.

Heart rate is optional: when a heart rate armband (tested with a COOSPO HW9)
is worn, each session also records the heart rate while pedaling.

## How it works

- A session starts with the first crank revolution and ends after 2 minutes
  without pedaling. Sessions shorter than 30 seconds of pedaling are dropped.
- Sessions are appended to `~/.local/share/health/desk-bike/sessions.jsonl`
  (the shared health data directory; override the root with `HEALTH_DATA_DIR`),
  one JSON
  object per line:

  ```json
  {"start": "2026-11-17T19:55:25+09:00", "end": "2026-11-17T19:56:03+09:00", "revolutions": 38, "moving_seconds": 38.7, "cadence_sq_seconds": 134512.4, "battery": 62}
  ```

  `battery` is the sensor's battery level (%), read once per connection
  through the standard Battery Service (0x2A19). It is the latest reading
  when the session is saved, and is left out when the sensor has none.

  With the armband, a session also has
  `"heart_rate_seconds": 600.0, "heart_rate_bpm_seconds": 70800.0, "easy_heart_rate_seconds": 580.0`:
  seconds of pedaling with a heart rate, the integral of bpm over them
  (average = `heart_rate_bpm_seconds / heart_rate_seconds`, here 118 bpm) and
  the seconds below `easy_heart_rate_max`. The fields are left out without
  the armband.
- The armband is found by name only (`HW9` by default), never by the Heart
  Rate service, so a chest strap nearby stays free for a bike computer. It
  is followed alongside the cadence sensor; heart rate counts only while the
  crank turns, and a value older than 5 s is not used.

- The sensor only advertises once the crank turns, so the first seconds of
  pedaling are never seen live. Once BlueZ trusts the sensor (see Usage), it
  connected on the first attempt, about 25 s after a restart; before that it
  took 1-3 minutes of repeated connect and service discovery timeouts
  (2026-12-16). Revolutions made meanwhile are recovered from the sensor's
  cumulative counter (kept in `~/.local/state/desk-bike/sensor.json`; the C3
  restarts it at 0 after a long sleep), and their time is estimated from the
  session's cadence.
- While running, `$XDG_RUNTIME_DIR/desk-bike/status.json` is rewritten every
  second for a status bar, and deleted on exit:

  ```json
  {"show": true, "state": "pedaling", "cadence": 72, "session_minutes": 3, "today_minutes": 21}
  ```

  `state` is `"pedaling"` or `"stopped"`. While pedaling with the armband,
  `"heart_rate": 118` is added (left out when stopped or without a fresh value).
- Power is only an estimate, `k * cadence^2`, good for comparing days with
  each other. `k` is applied when reading, so changing it recomputes every
  past session.

## Build

Needs Rust (edition 2024) and the D-Bus headers for BlueZ
(`libdbus-1-dev` and `pkg-config` on Debian/Ubuntu).

```sh
cargo test
cargo install --path .        # installs ~/.cargo/bin/desk-bike
```

## Usage

```sh
desk-bike run                 # record; keeps running. Spin the crank to wake the sensor.
desk-bike today               # Today: 20 min · 2 sessions · 1200 revs · 60 rpm · ~54 W · ~65 kJ
desk-bike days -n 7           # one row per day
```

The sensor accepts one Bluetooth connection at a time: disconnect phones and
bike computers from it while recording.

Mark the sensor and the armband as trusted once, so BlueZ keeps them (and
their services) instead of forgetting them as temporary devices between
sessions; without it each connection rediscovered the services and often
timed out (2026-12-16):

```sh
bluetoothctl devices                       # find the addresses
bluetoothctl trust <cadence sensor address>
bluetoothctl trust <armband address>
```

### Run it as a systemd user service

`~/.config/systemd/user/desk-bike.service`:

```ini
[Unit]
Description=Record pedaling on the under-desk bike from its BLE cadence sensor

[Service]
Type=simple
ExecStart=%h/.cargo/bin/desk-bike run
Restart=always
RestartSec=10
Nice=5

[Install]
WantedBy=default.target
```

```sh
systemctl --user daemon-reload
systemctl --user enable --now desk-bike.service
journalctl --user -u desk-bike -f
```

### Show it on an eww bar

```lisp
;; "deskbike", not "desk-bike": a "-" in an eww expression reads as minus.
(defpoll deskbike :interval "2s"
                  :initial `{"show":false}`
  `cat "$XDG_RUNTIME_DIR/desk-bike/status.json" 2>/dev/null || echo '{"show":false}'`)

(defwidget desk-bike []
  (box :class "desk-bike desk-bike-${deskbike.state ?: 'stopped'}"
       :space-evenly false :spacing 6
       :visible {deskbike.show ?: false}
    (label :text "󰂣")
    (label :visible {(deskbike.state ?: "stopped") == "pedaling"}
           :text "${deskbike.cadence ?: 0} rpm · ${deskbike.session_minutes ?: 0}m")
    (label :visible {(deskbike.state ?: "stopped") != "pedaling"}
           :text "${deskbike.today_minutes ?: 0}m")))
```

Any bar that can read a JSON file works the same way.

## Config

Optional `~/.config/desk-bike/config.toml`:

```toml
power_coefficient = 0.015      # W per rpm^2 (60 rpm ~= 54 W)
sensor_name_prefix = "CYCPLUS" # or any sensor advertising the CSC service
heart_rate_sensor_name_prefix = "HW9" # the armband's advertised name
easy_heart_rate_max = 135      # heart rate below this counts as easy
```

## License

MIT
