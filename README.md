# Heliobridge

[![CI](https://github.com/longsleep/heliobridge/actions/workflows/ci.yml/badge.svg?branch=main)](https://github.com/longsleep/heliobridge/actions/workflows/ci.yml)
[![Crates.io](https://img.shields.io/crates/v/heliobridge?logo=rust)](https://crates.io/crates/heliobridge)
[![Container](https://img.shields.io/badge/ghcr.io-heliobridge-blue?logo=docker)](https://github.com/longsleep/heliobridge/pkgs/container/heliobridge)
[![License](https://img.shields.io/github/license/longsleep/heliobridge)](LICENSE)

A local MQTT server for the **Growatt Nexa 2000** balcony storage system, and its DC-coupled sibling the
**NOAH 2000**: run it instead of the vendor cloud, and keep the device working on your own network.

> **A personal weekend project, built with heavy AI assistance.** It runs against exactly one device
> — the author's — on a home network, and it is written to be honest about what has actually been
> observed rather than to be a product. Treat it accordingly. It is not affiliated with or endorsed
> by Growatt.

## Status

The device talks to it, and Home Assistant both shows it and drives it.

**Working, verified against real hardware:**

- **Is the MQTT server the device connects to.** TLS on port 7006, MQTT 3.1.1, taking the device's
  identity from its CONNECT — the credentials it sends are its serial and a firmware constant, so
  they identify rather than authenticate. No separate broker to run: this is the design decision the
  rest follows from.
- **Decodes the protocol.** Obfuscated legacy Growatt framing, CRC-16/MODBUS, the input register
  map for telemetry, the holding register map for settings, and the datalogger's own config space.
  Records the device replays from its internal archive after a reconnect are decoded and logged but
  never treated as current, since they can be over an hour old. The hourly settings snapshot is taken
  too, which is how a change made in the vendor app becomes visible without reconnecting.
- **Serves everything over a control API** on a Unix socket — telemetry, settings, identity,
  datalogger configuration — and accepts writes.
- **Writes settings with read-back confirmation**, from an allowlist, because the device silently
  clamps out-of-range values rather than rejecting them and acknowledges a range write without
  saying what it stored.
- **Sets the device's clock**, which is otherwise the vendor server's job.
- **Optionally relays to the vendor cloud**, so the phone app keeps working — with a policy
  deciding how much authority the cloud keeps.
- **Records raw frames** for later analysis, including the ones the relay policy refused.
- **Publishes to Home Assistant** over your own broker, with MQTT autodiscovery. Eighty-seven entities
  per device, derived from the register maps rather than from a second list, and two availability
  topics — this program's own as a last will, the device's own as a telemetry watchdog — so a reading
  goes `unavailable` instead of flat-lining when the device drops off. Nothing publishes a substitute
  value, which is what keeps the Energy dashboard honest.
- **Accepts commands from Home Assistant**, through the same allowlist and the same read-back as the
  control API, so what appears in Home Assistant afterwards is what the device stored rather than what
  it was asked for.
- **Supplies the smart meter reading that smart self-use needs**, written straight into the inverter's
  holding registers. The device's own supported meters reach the same registers by polling a Shelly over
  the LAN, by Modbus, by a LoRa radio, or — for the vendor's documented integration — from the meter
  manufacturer's cloud by way of Growatt's. Writing the figure directly needs none of that: any source
  Home Assistant can read becomes usable, and no account anywhere is involved.
- **Holds a target output, delivering or charging**, through a work mode of its own, `target_output`: set a
  number and the device follows it, as often as you like, without the EEPROM wear that rewriting a slot's
  output power causes. A negative number charges the battery from the grid **at the power you choose**, which
  the device's own modes cannot do. See [Holding a target output](#holding-a-target-output).
- **Reads and publishes the datalogger's own configuration** — its network settings, its endpoint, its
  signal strength and the interval it reports on — and identifies the product from the type code the
  device reports, so a device page names the model and one assembled firmware version rather than three
  register values.
- **Notices the firmware the vendor's cloud advertises**, logs the URL, and can keep the image. Nothing
  installs it; the campaign is refused either way.

**Runs as a Home Assistant app** or as a container, from the same image — see
[Running as a Home Assistant app](#running-as-a-home-assistant-app).

**Retargeting the device's broker endpoint** by writing its config registers is deliberately
unimplemented, though it would remove the need for the DNS override below. The protocol for it is
understood; a wrong value there has no remote recovery.

**How fast and how faithfully the device follows a command** — latency for both ways of setting the
output, what each is accurate to, and what a loop holding your grid connection near zero actually needs —
is measured in [docs/output-response.md](docs/output-response.md).

## How it works

The Nexa 2000's datalogger speaks MQTT over TLS to a fixed cloud endpoint and performs **no
certificate validation**. So a local service can stand in for that endpoint with a DNS override —
point `mqtt.growatt.com` at the machine running Heliobridge — and no change to the device itself.
A destination NAT rule works equally well. Heliobridge generates its own certificate on first run.

With `--cloud-relay` it also dials the real endpoint and passes traffic both ways, so the vendor app
keeps working while everything is decoded locally.

**The relay has to find the real cloud, not this program.** If the DNS override that sends the device here
also answers heliobridge's own lookups, the relay resolves `mqtt.growatt.com` to its own host. It notices
when it dials an address of the machine it runs on and logs an error saying so, then keeps retrying as it
would after any failure; behind a container's port mapping the attempt fails at the cloud's certificate
instead. Three ways out, best first: point the datalogger at heliobridge directly (its broker address,
config registers 17–19, writable over Bluetooth with heliobind), so no override is needed; limit the
override to the device — a destination NAT rule matching its address, or a per-client rule in the DNS
server; or set `HELIOBRIDGE_CLOUD_RESOLVER` so the relay asks other name servers. The last is the one for
Home Assistant OS, where apps share the system's DNS. The cloud's certificate is checked either way, so a
wrong answer from a resolver can fail the connection but never make the relay trust another server.

## Products

The device names its product in the identity report it sends a few seconds into each session, and that
choice decides which register map heliobridge reads it with. Until then nothing is read back or announced
to Home Assistant: the same register means different things on different products.

| Product | Type code | Status |
|---|---|---|
| NEXA 2000 | 72 | Developed and verified against the author's device. |
| NOAH 2000 | 61 | From third-party register tables and owners' reads; never run against hardware here. |
| anything else | | Read with the NEXA's map. A device page names the product, but what a register means is a guess. |

A further product is one more register map: a `Map` variant, `.only(…)` on the entries that differ, and its
type code in `Product::CATALOGUED`, `Product::map` and `Product::targeting` — see
`src/growatt/v7/registers.rs` and `src/growatt/product.rs`.

## Configuration

One binary, no configuration file. Every option is a flag with a matching `HELIOBRIDGE_*`
environment variable; `--help` documents each one in full.

**Clearing a variable is the same as leaving it out.** `HELIOBRIDGE_MQTT_URL=` turns publishing off,
`HELIOBRIDGE_RECORD_DIR=` turns recording off, and a setting with a default falls back to it. The two
allowlists are the exception: empty is already their value, meaning admit everything.

The state directory holds the generated certificate, which the device does not verify and which is
regenerated when missing. Point `HELIOBRIDGE_STATE_DIR` somewhere durable to keep one across reboots.

| Variable | Default | What it does |
|---|---|---|
| `HELIOBRIDGE_LISTEN` | `0.0.0.0:7006` | Device-facing TLS listener |
| `HELIOBRIDGE_TLS_CERT` / `_KEY` | generated | Certificate presented to the device. A relative path is found in `HELIOBRIDGE_CERT_DIR` |
| `HELIOBRIDGE_CERT_DIR` | the state directory | Where a relative certificate and key are found |
| `HELIOBRIDGE_STATE_DIR` | `$TMPDIR/heliobridge` | Generated certificate and cached state |
| `HELIOBRIDGE_CONTROL_SOCKET` | off | Unix socket for the control API, mode 0600 |
| `HELIOBRIDGE_ALLOW_FROM` | any | Addresses and networks the device may connect from |
| `HELIOBRIDGE_ALLOW_DEVICES` | any | Device serials to serve |
| `HELIOBRIDGE_SLOTS` | `1` | How many of the nine schedule slots to expose |
| `HELIOBRIDGE_MQTT_URL` | off | Broker to publish to: `mqtt://host[:port]` or `mqtts://host[:port]` |
| `HELIOBRIDGE_MQTT_USER` / `_PASS` | *(unset)* | Broker credentials |
| `HELIOBRIDGE_MQTT_PASS_FILE` | *(unset)* | File holding the password, read at startup. Takes precedence over `_PASS` |
| `HELIOBRIDGE_MQTT_CLIENT_CERT` / `_KEY` | *(unset)* | Client certificate, for a broker that authenticates by one |
| `HELIOBRIDGE_MQTT_BASE` | `heliobridge` | Root of this program's own topics |
| `HELIOBRIDGE_MQTT_DISCOVERY_PREFIX` | `homeassistant` | Root Home Assistant watches for discovery |
| `HELIOBRIDGE_MQTT_INSTANCE` | the host name | Distinguishes this bridge from another on the same broker |
| `HELIOBRIDGE_ALLOW_WRITES` | `true` | `false` publishes every setting read-only and refuses every command |
| `HELIOBRIDGE_ALLOW_POWER_PLUS` | `true` | `false` does the same for `power_plus` alone |
| `HELIOBRIDGE_OFFLINE_AFTER` | `30` | Seconds without telemetry before the device is reported absent |
| `HELIOBRIDGE_CLOUD_RELAY` | off | Relay to the vendor cloud |
| `HELIOBRIDGE_CLOUD_RESOLVER` | the system's | Name servers to look the cloud up through, e.g. `9.9.9.9,1.1.1.1`; `system` or empty for the system's resolver |
| `HELIOBRIDGE_RELAY_MODE` | `controls` | How much authority the cloud keeps |
| `HELIOBRIDGE_RELAY_ANSWERS` | `cloud-only` | Which answers to earlier commands reach the cloud |
| `HELIOBRIDGE_RELAY_ACCESSORY_PAIRING` | `false` | Let the cloud write the accessory list, and nothing else in the config space |
| `HELIOBRIDGE_FIRMWARE_DIR` | off | Keep firmware the cloud advertises here |
| `HELIOBRIDGE_FETCH_FIRMWARE` | `false` | Download the advertised image, rather than only logging its URL |
| `HELIOBRIDGE_FIRMWARE_MAX_BYTES` | `16777216` | Cap on a single firmware download |
| `HELIOBRIDGE_RECORD_DIR` | off | Record raw frames for analysis |
| `HELIOBRIDGE_LOG` | `info` | Tracing filter, per subsystem |
| `SUPERVISOR_OPTIONS_URL` | off | Fetch options from the Home Assistant Supervisor (below) |
| `SUPERVISOR_MQTT_SERVICE_URL` | off | Fetch the broker from the Home Assistant Supervisor (below) |

### Configuration from the Home Assistant Supervisor

A Home Assistant app cannot read its options file as an unprivileged user, so heliobridge can ask the
Supervisor's API for them instead. Setting `SUPERVISOR_OPTIONS_URL` turns this on; the two URLs are named
for the Supervisor because both requests carry its token, `SUPERVISOR_TOKEN`, when that is set.

- `SUPERVISOR_OPTIONS_URL` (`http://supervisor/addons/self/options/config` in an app) answers the app's
  options. Each is the setting of the same name without the prefix, in lower case — `allow_writes`,
  `cloud_relay`, `relay_mode`, `cloud_resolver`, `allow_from`, `allow_devices`, `slots`, `offline_after`,
  `mqtt_url`, `mqtt_user`, `tls_cert`, `tls_key` — plus `log_level` for `HELIOBRIDGE_LOG` and
  `mqtt_password` for `HELIOBRIDGE_MQTT_PASS`. An option given wins over the flag and the variable; one
  absent or `null` leaves the setting alone. An option this version does not know is logged and ignored.
- `SUPERVISOR_MQTT_SERVICE_URL` (`http://supervisor/services/mqtt`) answers the broker, used unless the
  options name an `mqtt_url` of their own. Its host, port, TLS flag and credentials replace every broker
  setting.

Both answer in the Supervisor's envelope, `{"result": "ok", "data": {…}}`, so anything serving the same
JSON can stand in for the Supervisor. A request that fails, or a value of the wrong type, stops startup
with a message naming the URL; the subcommands never ask.

### Who may connect

Both allowlists are empty by default, and empty admits everything — one device on an isolated VLAN needs
neither. They are comma-separated:

```sh
HELIOBRIDGE_ALLOW_FROM=192.168.2.238,192.168.2.0/24,2001:db8::/32,fe80::/10
HELIOBRIDGE_ALLOW_DEVICES=0EXAMPLE00000001
```

An address that is not allowed is dropped on `accept`, before the TLS handshake. A serial that is not
allowed is answered with a CONNACK refusal at connect, before the session registers — so it never reaches
the control API, never becomes a Home Assistant entity and never has a frame recorded.

Both lists say what is *allowed*, and nothing else is implicit. Listing only IPv4 does not deny IPv6, and
loopback is not admitted unless `127.0.0.1` or `::1` is listed. An entry that cannot be parsed is a startup
failure, because the failure mode of a mistyped list is a device that silently stops connecting.

Neither replaces network isolation. The protocol's credentials are the serial plus a fixed string, so they
identify rather than authenticate, and the serial crosses a connection whose certificate the device does not
verify — anyone positioned to capture one already has it.

A relative `HELIOBRIDGE_MQTT_PASS_FILE` is resolved inside `$CREDENTIALS_DIRECTORY`, which systemd sets
for a unit using `LoadCredential=`:

```ini
LoadCredential=mqtt-pass:/etc/heliobridge/mqtt.pass
Environment=HELIOBRIDGE_MQTT_PASS_FILE=mqtt-pass
```

An absolute path is used as given. Trailing newlines are stripped. A file that cannot be read is a startup
failure.

### Standard variables

| Variable | Default | Effect |
|---|---|---|
| `TZ` | the host's zone | The zone the device's clock is set to |
| `SSL_CERT_FILE` | *(unset)* | A PEM bundle replacing the shipped trust anchors for outbound TLS |
| `SSL_CERT_DIR` | *(unset)* | A directory of them, same effect |

The device is sent local wall time, not UTC, so `TZ` sets the time the device runs on and the times its
schedule slots fire. Set it where the process is defined; a container defaults to `UTC`.

```sh
TZ=Europe/Berlin heliobridge
```

Mozilla's roots ship in the binary. `SSL_CERT_FILE` or `SSL_CERT_DIR` replaces them entirely — use it to
trust a private authority, such as a broker with a self-signed certificate. Naming a store that holds no
usable certificate is a startup failure.

```sh
SSL_CERT_FILE=/etc/ssl/certs/ca-certificates.crt heliobridge
```

### Relay modes

In every mode the vendor app keeps **displaying** correctly. What differs is what it may change:

- `full` — the app works as if this program were absent, including datalogger configuration. The
  cloud then also owns the clock, and could point the device away from here.
- `controls` (default) — the app still changes slots, output power, charge limits and the switches,
  but not the broker endpoint, DNS, timezone or clock, and nothing unrecognised. The vendor server
  was never observed sending anything outside the permitted set, so this costs no observed
  functionality.
- `observer` — the cloud sees everything and changes nothing. The right choice once settings are
  driven locally, since a second writer is only a way for two pictures to disagree.

**One exception, off by default.** `HELIOBRIDGE_RELAY_ACCESSORY_PAIRING=true` lets a cloud write reach the
**accessory list** — and only that register — while `controls` goes on refusing every other configuration
write. It exists because enrolling a meter through the vendor's own application is a three-stage
conversation between the cloud and the device, and in `controls` mode the app's first command is refused and
it reports a failed search.

Turn it on to pair a meter from the app, and leave it off otherwise: it is the one hole in the
configuration-write policy, and the register it opens is the one that decides which accessory this device
polls. The enrolment routes below do the same job without it.

Nothing the device sends is ever withheld from the cloud in any mode: a report cannot change the
device's behaviour, and withholding one only makes the app's picture wrong — which matters, because
the app writes whole register ranges back from that picture.

Worth remembering in every mode: "the cloud" is anyone who can reach the vendor broker knowing this
serial.

## Home Assistant

Set `HELIOBRIDGE_MQTT_URL` and the device appears through MQTT autodiscovery. Entities are derived from
the register maps, so a register gaining a name gains an entity.

```
heliobridge/<serial>/state              telemetry, JSON, one publish per cycle
heliobridge/<serial>/settings           holding-register values, retained
heliobridge/<serial>/status             connected, and when the last frame arrived — retained
heliobridge/<serial>/set                commands, JSON  {"slot1_output_power": 100}
heliobridge/<serial>/availability       online | offline — the device
heliobridge/bridge/<instance>/availability   online | offline — this program, as a last will
homeassistant/<component>/heliobridge/<serial>_<field>/config   discovery, retained
```

Each entity reads one field out of the shared object with a `value_template`, so a telemetry cycle is one
publish rather than sixty. Discovery is retained and republished on every broker connection, which makes a
broker restart, a network blip and a first start the same case; an entity that leaves the catalogue is
withdrawn with an empty payload rather than left behind. While the broker is away, retained messages wait
for it, the latest per topic, and telemetry is dropped. A broker that stops answering pings is given up on
within about 40 seconds and reconnected to, rather than left until the kernel notices.

**Two availability topics, listed by every reading with `availability_mode: all`.** This program dying is a
last will, which the broker publishes for us. A *device* going away is something only this program can see,
so it says so itself — after `HELIOBRIDGE_OFFLINE_AFTER` seconds without a telemetry frame, since the
device's own MQTT keepalive is 420 s and a half-open connection would otherwise leave stale readings on a
dashboard for seven minutes. The commonest reason for a device to go away is that it has powered itself
down for the night — [docs/sleep.md](docs/sleep.md) has the conditions that decide when, what it costs, and
how to meet them deliberately.

Nothing publishes a substitute value. No zero, no repeat of the last reading: on a `total_increasing` energy
sensor a zero reads as a counter reset and the next real value is counted as a day's worth of new energy, and
a repeated value is a flat line indistinguishable from a real one. The entity goes `unavailable` and Home
Assistant records a gap. Two entities carry only *this program's* availability, so they keep working through
an outage and say how stale everything else is: **Device connected** and **Last update**.

**Power is published as measured, not as the device presents it.** The device's own figures for solar,
battery and AC power are a summary for its app: balanced so they add up, which counts the inverter's
conversion loss as battery charge, and with small values shown as zero — so a frame can read 0 W of solar
beside four strings delivering 190 W. **PV power**, **Battery power** and **AC power** carry what
was measured instead: the strings' voltage times current, the battery's current times the inverter's input
voltage, and the inverter's own output at a tenth of a watt. That input voltage is published as **Inverter
input voltage**: it is the pack voltage only while current flows, and floats while the battery is idle.
**Conversion loss** is what the unit consumed itself — solar in, less battery and AC out. The device's
figures stay available as **… (reported)**, switched off: they are what the vendor's app shows. What is
measured depends on the product: a NOAH 2000 reports no battery measurement, so its Battery power stays the
device's own figure and it has no Conversion loss. For the
Energy dashboard, use the device's energy counters (PV energy today, Battery charge energy today, Battery
discharge energy today), which agree with the measured side. Telemetry and discovery are published once the
device has said which product it is, a few seconds into each session.

**On a stack, PV power includes the expansion packs' own panels.** The device reports an expansion pack's
solar only inside its own PV total, so on a NEXA with more than one pack, PV power is the larger of the
strings and that total. Across four hours of a four-pack stack, that matched the device's PV energy counter,
where the strings alone fell 27 % short. Two things follow: below 25 W of solar the device reports its total
as zero, so PV power falls back to the strings and misses the packs' solar there; and on a stack whose packs
have no panels, it can read a few watts above the strings. Battery power needs nothing of the kind: the
battery current it is taken from is the sum of every pack's own, and it matched the device's charge counter.

**On a stack of battery packs, an expansion pack is published by its serial, not by where the device lists
it.** The device reports each pack in a block of registers, but a block is a slot: the base unit's battery
hands the expansion packs slots 2–4 in the order it hears them, again at every start-up and whenever one drops
off its bus, so the pack in block 2 one morning can be in block 4 the next. Battery 1 is always the base
unit's own pack. The expansion packs are numbered from 2 in the order their serials sort, so a pack keeps its
number through any reshuffle, and **Battery N serial number** says which pack, by the label on it, that is.
Adding or replacing a pack can renumber the others once. A pack seen for the first time is published from its
second frame, so that a serial is only taken on once it has been seen twice. While packs change slots, a
slot can for a moment hold the first half of one pack's serial and the second half of another's, and that
serial must not become a pack. The heater and fault words, which carry a bit per slot, are moved to the packs
too. While the unit runs, packs change slots only when something has gone wrong, such as a pack dropping off
the battery's internal bus; each move is logged, and for that one frame a reading can land on the wrong pack.
The cell voltages are Battery 1's alone, so they do not say whether a stack is balanced.

**Commands** arrive as a JSON object on `heliobridge/<serial>/set`, naming a setting and a value — which is
what the discovery messages tell Home Assistant to send, and what `mosquitto_pub` can send by hand:

```json
{"slot1_output_power": 100}
{"grid_power_allowed": 1}
{"slot1_work_mode": "smart_self_use"}
{"slot1_start_time": "23:59"}
{"supplied_meter_reading": -250}
{"withdraw_meter_reading": 1}
```

A command goes through the same allowlist and the same read-back as the control API. The value republished
afterwards is what the device *stored*, which is not always what was asked: it clamps silently rather than
rejecting, so asking for more than a setting's ceiling shows up as the lower figure. A value outside a
register's documented range is refused before anything is sent, and a payload naming something unknown is
logged with the reason rather than being coerced into a register. One bad field refuses the whole payload.

`HELIOBRIDGE_ALLOW_WRITES=false` publishes every setting as a read-only diagnostic entity and refuses every
command; `HELIOBRIDGE_ALLOW_POWER_PLUS=false` does the same for that one setting, which stays visible. A switch
becomes a binary sensor, a choice an `enum` sensor, and everything else a sensor. Both close the entity and the
command topic together, so a retained or hand-published command cannot reach a control that was not offered.

Changing either replaces the setting entities rather than converting them: Home Assistant keeps
`number.…_charge_limit_upper` and `sensor.…_charge_limit_upper` apart, so history starts again under the new
entity, and automations naming the old one need updating. Treat it as a deployment decision rather than a
switch to flip back and forth.

For the Energy dashboard: `pv_energy_total` as solar production, `battery_charge_energy_today` and
`battery_discharge_energy_today` as the battery pair. The grid slots need a meter at the boundary, which this
device does not have: it cannot separate self-consumption from what crossed it. Supplying a reading (below)
does not change that — whatever measures the boundary is already the better source for those slots.

Several devices may share one broker: every device-facing topic and every `unique_id` carries the serial.
`HELIOBRIDGE_MQTT_INSTANCE` distinguishes two *bridges* on one broker, and appears in one topic only — this
program's own availability, where a shared name would make one bridge's shutdown mark another's entities
unavailable.

## Smart self-use

Work mode 2 regulates the inverter's output from a smart meter's reading of the grid connection. The device
accepts that reading written into four holding registers, so it needs no meter of its own:

```console
$ curl --unix-socket /run/heliobridge.sock -X PUT \
    -H 'content-type: application/json' -d '{"watts": 250}' \
    "http://local/devices/$SERIAL/meter-reading"
```

Positive is importing, negative is exporting. `DELETE` on the same path withdraws it. From Home Assistant the
same two operations are the **Supplied meter reading** number and the **Withdraw meter reading** button.

**Every write is a fresh submission, not a stored setting** — which the number does not look like, and one
consequence is worth knowing. Setting it from an automation or from *Developer tools → Actions* submits the
figure every time, whether or not it differs from the last. Typing into the box does not: the frontend keeps
the value it last sent and will not re-submit an unchanged one, so the same reading cannot be supplied twice
by hand that way. To send a figure again, call the action rather than retyping it:

```yaml
action: number.set_value
target:
  entity_id: number.nexa_2000_0example00000001_supplied_meter_reading
data:
  value: -250
```

or publish to the command topic directly with `mqtt.publish`, which is also what an automation should do if
it is already computing the figure.

**The reading is an error signal, not a target.** For each new reading the device adjusts its *own* output by
approximately that amount:

```text
new_output ≈ old_output + 0.75 × reading
```

The factor was measured at 0.68–0.81 for readings of 100–600 W, and closer to one-for-one at 10–20 W. It
matters only if you supply a figure and expect it as an output: with a real meter the shortfall is reported
back on the next reading and corrected then. Supply what a meter at the grid connection would read —
`household load − ac_output_power` — and the output converges on covering the house and keeps tracking it.
Supply a fixed target instead and the output walks in one direction until the battery limits it.

**Supplying the same figure again does nothing.** The device acts on the reading *changing*; a repeat keeps
it from expiring but moves nothing. [docs/output-response.md](docs/output-response.md) has the measured
latencies and what happens when readings stop — which is not what most people expect.

**A reading expires after about two minutes, and nothing here refreshes it.** Whatever holds the measurement
writes it again inside that window; stop writing and the device drops the reading and behaves as though no
meter were present.

**Two entities report what the device makes of it.** `meter_connected` says whether it currently holds a
reading at all — the only way to distinguish a genuine 0 W reading, meaning the grid is balanced, from no
meter, since both read 0 W. `meter_active_power` carries the reading it holds, and goes `unavailable` when it
holds none rather than reading a misleading zero.

Two behaviours worth expecting. Allow **three minutes** after selecting the mode before the output follows —
the vendor's own instructions say the same, and the first reading or two are ignored. And while a slot is in
work mode 2 the device **ignores that slot's `slot{n}_output_power`**; the entity is published `unavailable`
to say so, because the register still stores and reads back whatever is written to it.

⚠ Write a figure you have measured. The device acts on the reading without checking it against anything it
measures itself, so a wrong one is obeyed — an import that no load justifies will discharge the battery to
serve a load that is not there.

## Holding a target output

`target_output` is a slot work mode that only heliobridge offers. Choose it for a slot, set that slot's
**output target**, and heliobridge keeps the device at that figure:

- **A positive target is power delivered to the house**, like a slot's own output power.
- **A negative target is power drawn from the grid to charge the battery**, down to −700 W.

Why not just write the slot's output power? Because the device saves that setting to its memory chip on every
change, and an automation that follows the house's load changes it thousands of times a day. The output
target is heliobridge's own and costs nothing to change. Behind it, the device is in smart self-use and
heliobridge supplies the meter reading — the difference between your target and what the device delivers —
so the device's own controller does the moving.

From Home Assistant: set the slot's **work mode** to `target_output`, then set **Slot 1 output target** (or
the slot you chose). From the control API:

```sh
$ heliobridge control PUT /devices/$SERIAL/settings/slot1_work_mode '{"value":"target_output"}'
$ heliobridge control PUT /devices/$SERIAL/settings/slot1_output_target '{"value":-300}'
```

Choosing any other work mode for the slot leaves `target_output`. So does changing the slot's work mode in the
vendor's app: the device's own setting always wins.

### Charging from the grid at a power you choose

With `target_output` you choose how much the battery charges from the grid: a target of −300 charges it at
300 W and holds it there, and you can change the figure whenever you like — to charge gently through a cheap
hour, to stay under a fuse or an import limit, or to follow a dynamic tariff from an automation.

The device cannot do this by itself. Its own way to charge from the grid, a `battery_first` slot with grid
charging allowed, takes whatever the battery accepts, up to about 700 W, and nothing in the vendor's app sets
how much.

To charge at 300 W:

1. Turn on **Grid power allowed** and **AC couple enabled**. Both are needed; the next section says why.
2. Set the slot's work mode to `target_output`.
3. Set its output target to −300.

```sh
$ heliobridge control PUT /devices/$SERIAL/settings/grid_power_allowed '{"value":1}'
$ heliobridge control PUT /devices/$SERIAL/settings/ac_couple_enabled '{"value":1}'
$ heliobridge control PUT /devices/$SERIAL/settings/slot1_work_mode '{"value":"target_output"}'
$ heliobridge control PUT /devices/$SERIAL/settings/slot1_output_target '{"value":-300}'
```

The battery sets the ceiling: the device never draws more than about 700 W, and a cold battery takes less
(see [What the device does](#what-the-device-does)). A target of 0 or above ends the charge.

### What the two grid settings do

A positive target is always followed. Whether a negative one may charge from the grid is decided by two
switches together:

| Grid power allowed | AC couple enabled | Negative target |
|---|---|---|
| off | off or on | **held at 0 W** — the state says `limited` |
| on | off | **held at 0 W** — the state says `limited` |
| on | on | **the battery charges from the grid** |

- **Grid power allowed** is the device's own switch for charging from the grid. With it on, the device answers
  a meter reading below its output by drawing from the grid, which is how a negative target works. The same
  switch also lets a `battery_first` slot charge from the grid.
- **AC couple enabled** does nothing on the device itself. In the vendor's app it means "charge from the
  surplus my other inverters export", and heliobridge reads it the same way: as your consent for the target
  to draw from the grid.

Two switches, so that turning on grid charging for a night-time `battery_first` charge cannot, by itself, let
a target draw from the grid. A positive target never asks the device for less than nothing, so it cannot start
a draw whatever the switches say.

Taking the consent back during a draw — either switch off — ends it. Grid charging off stops the device
drawing by itself, within a frame; AC coupling off makes the target 0 W from the next frame, and the draw
winds down from there like any other step.

### What the device does

- **Delivering moves in 10 W steps, rounding down.** A target of 235 W is held at 240 W, the nearest step. A
  change settles in about 15–20 seconds.
- **Charging is not stepped**, and settles in about 20 seconds.
- **A cold battery takes less.** Below about 10 °C the battery asks for a much smaller charging current: on one
  7 °C morning it took about 450 W, and from the grid 420 W, whatever more was asked for. A target beyond that
  is out of reach until the battery warms. Charging warms it, and so does delivering.
- **Switching from charging to delivering takes about a minute**, and longer after a charge held at the
  battery's limit: the device keeps counting what it was asked for beyond what the battery took, and works
  that off first. Turning grid charging off straight after a charge, delivering came back after about four
  minutes; the state says `limited` until it does.
- **At the discharge floor the inverter stops.** When the battery falls to `charge_limit_lower`, delivering
  stops, and resumes only once the battery is 5 points above it. Even then the inverter may stay idle: a
  target was seen to bring nothing back for six minutes. A short spell in `load_first` with some output power
  restarts it, after about 80 seconds, and the target then works at once.

### The state

**Output target state** says what heliobridge is doing:

| State | Meaning |
|---|---|
| `off` | No slot is in `target_output`. |
| `waiting` | A slot is, but it is not the slot in charge right now, or the device has not reported enough yet. |
| `tracking` | Moving towards the target. |
| `holding` | On target. |
| `limited` | The target cannot be reached right now. Either it asks to charge from the grid and the switches above do not allow it, so 0 W is held instead, or the device has stopped answering — a battery that takes no more, the discharge floor, an idle inverter, or the device still working off a charge. While a charge is held at the battery's limit heliobridge nudges once a minute rather than every 20 seconds, so as not to add to what the device has to work off later. |
| `refused` | Nothing is being steered, and the reading is withdrawn: a meter is enrolled with the device. A real meter writes the same registers, and the two would fight. |

The log says why on every change of state. While a slot is in `target_output` the meter reading belongs to
heliobridge, and supplying one yourself is refused.

## Enrolling an accessory on the local network

A meter on the local network is searched for by mDNS, chosen from what answered, and then polled by
address. Three stages, three calls:

```console
$ SERIAL=0EXAMPLE00000001
$ SOCK="--unix-socket /run/heliobridge.sock"

$ curl -N $SOCK -X POST -H 'content-type: application/json' \
    -d '{"model":"shelly-pro-3em"}' \
    "http://local/devices/$SERIAL/accessories/network/discovered/search"
{"serial":"187723572702975","mac":"aa:bb:cc:dd:ee:ff"}
{"found":1,"duration_seconds":60}

$ curl $SOCK -X POST -H 'content-type: application/json' \
    -d '{"serial":"187723572702975"}' \
    "http://local/devices/$SERIAL/accessories/network/discovered"
{"serial":"187723572702975","mac":"aa:bb:cc:dd:ee:ff","access":0,"state":"paired",
 "state_code":3,"address":"192.168.2.212","in_use":true,"waited_seconds":9}

$ curl $SOCK "http://local/devices/$SERIAL/accessories"
{"accessories":[{"transport":"network","kind":"discovered","entry":111,"mode":7,
  "name":"187723572702975","state":"paired","state_code":3,
  "serial":"187723572702975","mac":"aa:bb:cc:dd:ee:ff","address":"192.168.2.212",
  "in_use":true,"manufacturer":"shelly","model":"SPEM-003CEBEU","access":0,
  "communicating":true}]}
```

The search streams one line per accessory as the device reports it, then a summary, and runs for the
device's own sixty seconds. Start a second search while one is running and it joins that one rather than
restarting it. `{"model": …}` resolves to an mDNS service and the device's accessory type; name them
directly with `{"service":"_http._tcp.","type":2}` for a model this build does not list.

The serial the confirm takes is the one the search reported. One the device never found is not refused
here — it simply changes nothing, and the reply shows the entry unchanged and `in_use` null.

**`access` decides whether the device uses the reading.** It defaults to `0`, which puts the meter in
service. Pass `1` and the device polls the accessory and reports its figures while its own
`meter_active_power` and `meter_connected` stay at zero. Both look identical in the accessory list, so
`in_use` in the replies above is read from telemetry, not from the list.

**`entry` is how a record is addressed.** It is the device's own number for it, not something a caller
chooses — every search sends `111` and the device puts the entry where it likes — so it is read from the
listing and used:

```console
$ curl $SOCK "http://local/devices/$SERIAL/accessories/network/discovered/111"
{"transport":"network","kind":"discovered","entry":111,"mode":7,"state":"paired",…}

$ curl $SOCK -X DELETE "http://local/devices/$SERIAL/accessories/network/discovered/111"
{"accessories":[{"transport":"network","kind":"discovered","entry":111,"mode":7,
  "name":"187723572702975","state":"deleted","state_code":5,
  "serial":"187723572702975","mac":"aa:bb:cc:dd:ee:ff","address":"192.168.2.212",
  "in_use":null,"manufacturer":null,"model":null,"access":null,"communicating":null,"blocks":null}],
 "detail":"a delete tombstones the entry rather than removing it; a later search revives it in place, keeping its number"}
```

The serial and the MAC are accepted wherever either appears.

⚠ **A search is refused while an accessory is paired, and that refusal matters.** Searching over a live
entry does not restart it: the device makes a *second* entry, whose search finds nothing, and whose presence
stops the paired accessory being polled until it is deleted. Replacing one is `{"model":…,"replace":true}`,
which deletes first.

The same second entry can come from outside: a pairing in the vendor's app that fails part-way leaves one
behind, and the paired meter stops being used with nothing else saying why. heliobridge logs a warning
whenever the device's report shows an unpaired entry beside a paired one, and the listing marks it with
`"blocks"`, the number of the paired entry it is blocking. Deleting that entry alone restores the reading;
the pairing is not touched.

Delete and re-enrol without a restart in between, and keep the gap short: the accessory list rides in the
connect-time report the vendor's cloud reads, so a reconnect inside that window tells it the accessory is
gone. Whether that has any lasting effect on the vendor application is unestablished — its meter display
comes and goes on its own — but there is no reason to send it a state that is about to be untrue.

**The routes read `accessories/<transport>/<how it was acquired>/`.** `discovered` is the one found by
mDNS and enrolled above. A device can hold others that a server reaches by an address it supplies — several
can coexist — and those appear in `GET /accessories` as `kind: "dialled"`. Nothing here searches for, enrols
or removes them, and `accessories/network/dialled/` is reserved for when something does. The transport alone
would not have separated the two, since both are on the local network and share one register.

Accessories the vendor binds through its own cloud — its smart plugs, of which there may be several —
appear in neither list, so an empty reply does not mean nothing is attached.

A paired accessory survives a datalogger restart and the device resumes polling it unasked; nothing here
has to re-assert it.

⚠ **The accessory has to be on the device's own network segment.** mDNS is link-local, so a responder one
subnet away is never found, and wireless client isolation defeats the search with no error anywhere.

Enrolment is not exposed to Home Assistant: it needs a person to choose from a list. The result is —
`accessory_list` as a diagnostic, with `meter_connected` beside it.

## Pairing an accessory on the LoRa radio

The device has a LoRa radio, on its power controller rather than the datalogger. An accessory that arrives
over it is not given an address — it is adopted, during a window this opens:

```console
$ curl --unix-socket /run/heliobridge.sock -X POST \
    "http://local/devices/$SERIAL/accessories/lora/pair"
```

From Home Assistant it is the **Pair a LoRa accessory** button.

Then put the accessory into its own pairing state, however it is done for that accessory. The window
closes on its own and the register clears itself, so nothing has to be turned off afterwards and nothing
is left open by a caller that forgets.

**Which accessory gets adopted is decided by the accessory.** The command carries no type and no serial,
so this cannot pair a named device: whichever one is asking to be paired at that moment is the one that
ends up paired.

An accessory on the **local network** is enrolled the other way, in the three stages above.

⚠ While the window is open the device will adopt an accessory that asks to be adopted, and nothing in the
protocol authenticates either side. Press it when you are standing next to the hardware, not on a
schedule.

## Firmware the cloud advertises

The vendor's cloud advertises a firmware update by writing a URL into datalogger configuration register 80,
about once an hour until the device installs it. The relay policy refuses cloud writes to the configuration
space, so it never reaches the device.

**This needs `HELIOBRIDGE_CLOUD_RELAY`.** An advertisement arrives on the relay's cloud-to-device path;
without a relay the device never hears from the vendor's cloud through this program, so there is nothing to
notice and nothing to fetch.

With a relay, the advertisement is logged in full whether or not anything is kept, URL included:

```
the cloud advertised a firmware update source="configuration register 80"
  url=https://cdn.growatt.com/update/device/GB/autoUpgrade/…/PCGU-41-00-4026-000.bin
  file=PCGU15121414xxxxxxxxxx90004026-PCGU-41-00-4026-000.bin refused=true fetch=false
```

`HELIOBRIDGE_FIRMWARE_DIR` keeps the image as well, and `HELIOBRIDGE_FETCH_FIRMWARE=true` downloads it.
Fetching is off by default: an advertisement is traffic that arrives anyway, while downloading reaches out
to a vendor host. An image already on disk is left alone, so an hourly campaign costs one download. The
transfer is capped, is written under a temporary name and renamed once complete, and its SHA-256 is logged
so the file can be compared with an image already held.

The request presents the same user agent and cache directive the datalogger's own firmware sends, and
nothing else — this program does not announce itself to the vendor's CDN. Both `http` and `https` sources
are fetched (the vendor moved to `https` in October 2026). The CDN's certificate is checked against the same
trust anchors as the cloud relay — the built-in roots, or `SSL_CERT_FILE`/`SSL_CERT_DIR` — so a source they
do not vouch for is refused rather than downloaded.

**Nothing installs firmware.** The image is stored and that is all.

## Control API

HTTP over the Unix socket, so `curl --unix-socket` is the whole client. Errors are
`application/problem+json`.

```
GET    /healthz
GET    /devices                              connected devices
GET    /devices/{device}                     summary: model, firmware, endpoint, clock skew
GET    /devices/{device}/identity            the datalogger's self-report
GET    /devices/{device}/telemetry           every decoded input register
GET    /devices/{device}/telemetry/{key}
GET    /devices/{device}/settings            cached settings
GET    /devices/{device}/settings/{key}
PUT    /devices/{device}/settings/{key}      write, then read back to confirm
POST   /devices/{device}/settings/{key}/read refresh from the device
GET    /devices/{device}/config/{key}        datalogger configuration
PUT    /devices/{device}/config/{key}        write one config register
POST   /devices/{device}/config/{key}/read
POST   /devices/{device}/config/read         ?registers=a,b,c or ?all — streamed
GET    /devices/{device}/actions
POST   /devices/{device}/actions/{key}       restart the datalogger
PUT    /devices/{device}/meter-reading       supply a meter reading: {"watts": <signed>}
DELETE /devices/{device}/meter-reading       withdraw it
GET    /devices/{device}/accessories              everything enrolled, on either transport
POST   …/accessories/network/discovered/search    search: {"model":"shelly-pro-3em"} — streamed
POST   …/accessories/network/discovered           enrol one a search found: {"serial":"…"}
GET    …/accessories/network/discovered/{entry}   one record
DELETE …/accessories/network/discovered/{entry}   remove that one
POST   /devices/{device}/accessories/lora/pair    open a pairing window on the LoRa radio
```

A supplied meter reading expires after about two minutes and nothing here refreshes it, so a caller that
wants one to persist writes it again inside that window. The device reports what it holds as
`meter_active_power`, and `meter_connected` says whether it holds one at all.

A `{key}` is a field name or a register number. The config space is 146 registers, 0 to 145; the device
volunteers 32 of them on connect and answers the rest only when asked.

The telemetry routes report the device's registers as they are, so on a stack `battery2_*` means *block 2*,
whichever pack is in it; `battery2_serial` says which. Only Home Assistant gets the packs sorted out.

### Without curl

`heliobridge control` is a client for the same API, for where there is no `curl` — inside the container
image, for one. It reads the same `HELIOBRIDGE_CONTROL_SOCKET` and takes a method, a route and an optional
JSON body:

```sh
$ heliobridge control GET /devices
$ heliobridge control PUT /devices/$SERIAL/settings/slot1_output_power '{"value":100}'
```

It prints the answer as it arrives, so a streamed one shows line by line, and exits non-zero on an error
status, with the status and the answer on standard error.

### Reading configuration in bulk

`config/read` answers `application/jsonl` — one JSON object per register as the device answers for it, then
a final summary line. Name the registers with `?registers=`, or the whole space with `?all`; one or the
other, not both. `?batch=N` sets how many registers go in each request frame.

```console
$ curl -N --unix-socket /run/heliobridge.sock -X POST \
    "http://local/devices/$SERIAL/config/read?registers=update_url,sdk_version,76"
{"register":76,"name":"wifi_signal","role":"dynamic","value":"-63"}
{"register":80,"name":"update_url","role":"dynamic","value":"http://cdn.growatt.com/update/…"}
{"register":61,"name":"sdk_version","role":"metadata","value":"IDFSDK:v4.4.3"}
{"requested":3,"answered":3,"silent":[]}
```

Answers arrive out of order and tens of seconds behind the request, which is why the response streams.
Reading the whole space takes about 37 s at `batch=1` and about 19 s at `batch=8`. Closing the connection
stops the reading.

`silent` lists registers that answered nothing; some are simply unpopulated. `role` is `identity` for
fields that carry the serial, the Wi-Fi passphrase or the Bluetooth handshake key.

## Running as a Home Assistant app

The app runs on Home Assistant OS, on 64-bit systems (`aarch64`, `amd64`).

1. Click the button to add this repository to your Home Assistant

   [![Add the repository to your Home Assistant](https://my.home-assistant.io/badges/supervisor_add_addon_repository.svg)](https://my.home-assistant.io/redirect/supervisor_add_addon_repository/?repository_url=https%3A%2F%2Fgithub.com%2Flongsleep%2Fheliobridge)

2. Reload the app store and search for `Heliobridge`
3. Install it. It needs an MQTT broker app, such as Mosquitto, and takes the broker's address and a user
   from Home Assistant
4. Check the options; the defaults keep the vendor app working
5. Start the app and check its log: the device appears once it connects on port 7006 —
   [haos/DOCS.md](haos/DOCS.md) says how to send it there

Pick the container or the binary for anything else, and for what the app cannot offer: recording raw
frames, keeping advertised firmware, and a control API reachable from outside its container.

## Running in a container

`ghcr.io/longsleep/heliobridge`, for `linux/amd64` and `linux/arm64`. Each release is tagged three ways:
the full version, `major.minor`, and `latest`, which points at the highest release. Pin a full version in
anything you deploy.

The device connects to port 7006, and the container needs one writable volume for the state directory.

```sh
podman run -d --name heliobridge \
  -p 7006:7006 \
  -v heliobridge-state:/state \
  -e HELIOBRIDGE_STATE_DIR=/state \
  -e HELIOBRIDGE_MQTT_URL=mqtt://broker.lan:1883 \
  -e HELIOBRIDGE_CONTROL_SOCKET=/state/control.sock \
  -e HELIOBRIDGE_RECORD_DIR= \
  -e HELIOBRIDGE_CLOUD_RELAY=false \
  -e HELIOBRIDGE_RELAY_MODE=controls \
  --read-only --cap-drop ALL --security-opt no-new-privileges \
  ghcr.io/longsleep/heliobridge:latest
```

`docker run` takes the same arguments. Under rootless Podman add `--userns=keep-id` if the volume is a
host path rather than a named volume, so the uid inside matches the owner outside.

The volume must be writable by uid **65532**, which the image runs as. A new named volume takes that
owner from the image's `/state` on first use; a host path needs `chown 65532:65532`, and so does a named
volume first used with an image up to 0.9.0, which Docker left owned by root:

```sh
docker run --rm -v heliobridge-state:/state busybox chown 65532:65532 /state
```

### Compose

```yaml
services:
  heliobridge:
    image: ghcr.io/longsleep/heliobridge:latest
    restart: unless-stopped
    ports:
      - "7006:7006"
    environment:
      # Holds the generated certificate, and is the only path written to.
      HELIOBRIDGE_STATE_DIR: /state
      HELIOBRIDGE_MQTT_URL: mqtt://broker.lan:1883
      # Placed in the state volume, which is already mounted; replaced on each start. Omit the
      # variable to run without the control API.
      HELIOBRIDGE_CONTROL_SOCKET: /state/control.sock
      # Empty turns raw frame recording off. It writes about 10 MB a day, so name a path under a
      # volume only while diagnosing something.
      HELIOBRIDGE_RECORD_DIR: ""
      # Whether to also connect to the vendor cloud.
      HELIOBRIDGE_CLOUD_RELAY: "false"
      # What the cloud may change while relaying: full, controls, or observer.
      HELIOBRIDGE_RELAY_MODE: controls
      HELIOBRIDGE_LOG: info
    volumes:
      - state:/state
    read_only: true
    cap_drop:
      - ALL
    security_opt:
      - no-new-privileges:true

volumes:
  state:
```

Works with `docker compose` and `podman-compose`.

### Reaching the control API

The control API is a Unix socket, so it is not published as a port. In the examples above it sits in the
state volume, and is reached from the host through that volume's path:

```sh
curl --unix-socket /var/lib/docker/volumes/heliobridge_state/_data/control.sock \
     http://localhost/devices
```

Or from another container that mounts the same volume. There is no shell to `exec` into.

The binary is its own client, though, so `docker exec` can run that instead:

```sh
docker exec heliobridge /heliobridge control GET /devices
```

### Health

`GET /healthz` on the device-facing port answers `ok` when the server is serving. It is answered from
anywhere, ahead of `HELIOBRIDGE_ALLOW_FROM`, so a supervisor checking from another container — Home
Assistant's watchdog, say — reaches it too; it says nothing a port scan would not:

```sh
curl http://127.0.0.1:7006/healthz
```

`heliobridge healthz` asks the same question and exits 0 or 1, which is what the image's `HEALTHCHECK`
runs. It reports whether the server is serving — not whether a device is connected, which is expected to
be absent for hours at a time.

### Relaying to the vendor cloud

Off by default in a container as everywhere else. `HELIOBRIDGE_CLOUD_RELAY=true` needs outbound TCP to
`mqtt.growatt.com:7006` and no further setup. To trust a private authority for your own *broker*, mount
it and set `SSL_CERT_FILE`.

## Building for another machine

`cargo build --release` links against the build host's glibc, so the result will not start on a distribution
older than that host. The release targets are **musl** instead, which links statically: one binary per
architecture, running on any Linux of that architecture.

```sh
cargo install cargo-zigbuild
pip install ziglang        # or Zig from ziglang.org, or a package manager

cargo zigbuild --release --target x86_64-unknown-linux-musl
cargo zigbuild --release --target aarch64-unknown-linux-musl
```

Both targets install with the toolchain, and the command is the same for either — including the host's own
architecture, so there is one recipe rather than one per machine.

Zig is there because the crypto provider that rustls and rcgen pull in compiles C and assembly, which a
cross build needs a C toolchain for. Zig ships a complete one for every target and `cargo-zigbuild` puts it
where cargo expects a linker; the alternative is a separate C cross compiler per architecture, and nothing
packages one for aarch64-musl. Installed as a Python package, Zig has no `zig` executable, so
`cargo-zigbuild` finds it through `python3 -m ziglang` — put the environment holding it on `PATH`.

## Design

- Library plus thin binary. The protocol layer is pure `bytes → values` with no I/O, so it is
  tested against recorded frames rather than against hardware.
- `#![forbid(unsafe_code)]`, edition 2024, and lints that deny `unwrap`, `expect`, slice indexing
  and unchecked arithmetic in the library.
- One seam between the server and the manufacturer: framing, decoding, commands, the register
  catalogue, the relay policy, the cloud endpoint and firmware are each a trait the server owns and a
  driver implements. Only the binary names Growatt, and a test fails the build if anything else does.

## Safety

Writing to registers this device does not document is **not** safe. Vendor guidance is explicit that
bypassing the AC charging controller's limits risks thermal runaway. Heliobridge restricts writes to
an allowlist of settings the vendor app itself exposes, and that restriction is structural — an
allowlist expressed as a type — rather than a runtime check.

The datalogger's config space is treated more cautiously still: the endpoint registers can be read
but are not exposed for writing, because a wrong value there strands the device somewhere only
Bluetooth can reach it.

## Related projects

Two existing projects with overlapping goals, both worth looking at first — either may suit you
better than this one:

- **[GroBro](https://github.com/robertzaage/GroBro)** — an MQTT bridge for Growatt NOAH and NEXA
  devices with Home Assistant autodiscovery, including local-only operation.
- **[nexa-mqtt](https://github.com/mgerczuk/nexa-mqtt)** — bridges the Nexa into Home Assistant
  through Growatt's **cloud** API. Different trade-off: it needs the vendor cloud and an account,
  but it needs nothing on your network.

## Licence

Licensed under the Apache License, Version 2.0 — see [LICENSE](LICENSE).

Copyright 2026 Simon Eisenmann. See [NOTICE](NOTICE).
