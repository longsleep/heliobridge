# Heliobridge

Heliobridge stands in for the Growatt cloud on your own network. Your NEXA 2000 or NOAH 2000 connects to it
instead of the vendor's server, and its readings and settings appear in Home Assistant through MQTT
discovery. With the relay on, the vendor app keeps working too.

## Before you start

**An MQTT broker.** The app needs one before it installs; the official Mosquitto broker app is enough. The
broker's address and a user for heliobridge come from Home Assistant, so there is nothing to enter.

**The device has to reach this app on port 7006.** Its datalogger connects to `mqtt.growatt.com:7006` and
does not check the certificate it is shown, so it accepts heliobridge in the cloud's place once that name or
address leads here. Any one of these does it:

- **Point the datalogger at Home Assistant directly.** Its broker address can be changed over Bluetooth with
  [heliobind](https://longsleep.github.io/heliobind/), and then nothing else on the network changes.
- **A DNS override** for `mqtt.growatt.com` pointing at Home Assistant's address, in your router, AdGuard
  Home or Pi-hole. Limit it to the device's address if your DNS server can.
- **A destination NAT rule** on your router, sending the device's traffic to port 7006 to Home Assistant.

**Nothing else may hold port 7006 on Home Assistant.** A setup made for GroBro often has the Mosquitto app's
SSL listener moved to port 7006, under *Network* in its settings, and then the device keeps reaching
Mosquitto instead of this app. Put Mosquitto's `8883/tcp` back on 8883, or clear it, restart Mosquitto, and
make sure this app's `7006/tcp` is 7006. Home Assistant cannot give one port to two apps, so whichever started
second will not have had it.

## Options

| Option | Default | What it does |
|---|---|---|
| Allow writes | on | The device's settings are controls in Home Assistant. Off shows them read-only |
| Allow Power+ | on | Power+ can be switched from Home Assistant |
| Relay to the vendor cloud | on | The vendor cloud and app keep seeing the device |
| Relay mode | `controls` | How much the cloud may change, below |
| Cloud name servers | `86.54.11.100,9.9.9.10` | Where the relay looks the cloud up, below |
| Allowed device addresses | any | Addresses or networks the device may connect from |
| Allowed device serials | any | Serial numbers to serve |
| Schedule slots | `1` | How many of the nine schedule slots to show |
| Offline after | 30 s | How long without a reading before the device shows unavailable |
| Broker URL, user, password | Home Assistant's broker | A different broker, `mqtt://host:port` |
| Certificate file, key file | generated | A certificate of your own, below |
| Log level | `info` | `debug` shows every frame |

**In YAML mode, delete an option you do not want rather than leaving it empty.** `allow_from:` with nothing
after it is refused when saving; without the line, heliobridge uses its own default.

### The relay

With the relay on, heliobridge passes the device's traffic on to the Growatt cloud, so the vendor app keeps
its data. The relay mode decides what the cloud may change:

- `controls` — the app can still change slots, output power, charge limits and the switches, but not the
  device's network settings, its clock, or anything heliobridge does not recognise.
- `observer` — the app shows everything and changes nothing. Choose this once Home Assistant drives the
  device, so two controllers do not fight over the same settings.
- `full` — the app works as if heliobridge were not here, including the device's network settings, which
  means the cloud could point the device away from heliobridge.

Switch the relay off to leave the cloud out entirely.

**Cloud name servers.** If a DNS override sends `mqtt.growatt.com` to Home Assistant, it sends the relay
there too, and the relay would connect to itself. The default asks two public resolvers instead — DNS4EU and
Quad9, both unfiltered — and only for the relay's own lookup of the cloud. The cloud's certificate is checked
either way. Set the option to `system` to use Home Assistant's own resolver, for instance when the device is
pointed at Home Assistant directly and there is no override. Clearing it does not work: an option with a
default comes back with that default.

**Allowed device addresses.** Heliobridge accepts the device's connection only from the addresses and
networks listed here, such as `192.168.2.238` or `192.168.2.0/24`; any other connection is dropped. Leave it
empty to accept connections from anywhere. The log shows the address each connection comes from as
`peer=`.

### A certificate of your own

Heliobridge makes its own certificate at every start, which the device accepts. To present one of yours,
put the certificate and its key in Home Assistant's `/ssl` folder and name both files, such as
`fullchain.pem` and `privkey.pem`. Heliobridge runs as an unprivileged user, so the key has to be readable
by others; if it is not, the app stops at startup and says so.

## The control API

Everything the device reports, and a few things Home Assistant does not offer — searching for and removing
accessory entries, reading the datalogger's configuration — is also on heliobridge's control API. In the
app it is reached from inside the container with `heliobridge control`, for instance from the *Advanced SSH
& Web Terminal* app:

```sh
docker exec addon_<repository>_heliobridge /heliobridge control GET /devices
```

That needs the terminal app's protection mode off, which gives it control over every container on the
system. Turn it back on afterwards. `docker ps` shows the container's full name. The routes are listed in
the [README](https://github.com/longsleep/heliobridge#control-api).

## What the app does not do

- **Keep a generated certificate.** It is made again at every start, in memory. The device does not mind.
- **Record raw frames, or keep firmware images the cloud advertises.** Both need a folder you can read files
  from, and the app has none. Run heliobridge as a container or a binary for that.

## Help

Issues go to [GitHub](https://github.com/longsleep/heliobridge/issues). Include the app's log, with the
log level at `debug` if the problem is with the device.
