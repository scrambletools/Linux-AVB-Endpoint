# avb-endpointd: this computer's entities, for any app

Status: reviewed by triib (2026-11-08). Steps 1 and 2 began in
scrambletools/avb, where avb-endpointd 0.1.0 and 0.1.1 were released,
and moved here with their history (2026-11-09). Step 2 is released
from here as avb-endpointd 0.2.0 and avb-pipewire 0.1.1, tagged
avb-endpointd-v0.2.0 (2026-11-10); triib runs step 1.

## Why

A person should be able to put this computer on an AVB network as a
talker that any app plays into, as it would into speakers, without plaa
or triib running. Today neither can do that:

- plaa's entity lives inside plaa. Its one stream output sends a copy
  of what plaa itself plays, and only while plaa runs.
- triib's entities run in triib-endpointd, which outlives triib's window
  and already gives each stream a PipeWire device apps play into or
  record from. But only triib starts it, with nothing at login, and it is
  triib's: plaa can't add an entity to it.

Two programs running entities on one interface also each carry the same
machinery: an MRP participant, with plaa's sharing, handoff and
step-aside logic so that the two don't withdraw each other's
declarations; a raw socket helper (plaa-netraw, triib-netraw); a link
unit (plaa-link@, triib-link@); and starting gptpd.

avb-endpointd is triib-endpointd moved out of triib and made
neutral: one daemon per interface in the person's session, running every
entity on the computer, whichever app made it. Each stream's audio comes
from or goes to a PipeWire device. plaa and triib become two ways to
configure it.

## What it does, and what it leaves to the programs

It does, as triib-endpointd does now:

- run the computer's entities on one interface from a configuration
  file: ADP, the AEM responder, ACMP, MAAP, MSRP and MVRP in one shared
  participant, CVU SRP for AVB Lite, and gPTP from gptpd;
- send and receive each entity's streams with avb-stream's threads,
  under RealtimeKit, as now (see "The data path");
- give each stream output a PipeWire playback device, and each stream
  input a recording device. A stream can instead use a cpal device, a
  tone or silence;
- keep what controllers change (names, formats, transit times, clock
  sources, mappings, bindings) in the configuration file;
- start gptpd and the link unit on the interface, as both programs do
  now.

It leaves to the programs:

- controllers. plaa's and triib's controllers stay in their apps, as
  neither reserves streams;
- choosing what each app plays into a device or records from it. To the
  daemon, plaa is one more app playing into a device.

## Library and daemon

triib builds from crates.io on Linux, macOS and Windows, and uses the
daemon's types on all three: the configuration, status and meters, and
the entity IDs, in its host, meter, preset and network views. So
`avb-endpointd` is published in two halves:

- **A library** that builds everywhere: the configuration file's types,
  with load and save under the file lock, the model files, the status
  and meters readers, the paths, the unit's start, disable and state,
  and `entity_id`. triib-store's load, save and paths that the daemon
  uses move with it.
- **The daemon**, Linux only, behind a feature.

The daemon and the apps no longer ship together, so:

- each app's package needs a minimum avb-endpointd version;
- readers take values they don't know as "other", as status's Setup
  does now.

## Shape

### The unit

- `avb-endpointd@<interface>.service` is a systemd user unit template
  in `/usr/lib/systemd/user`. `ExecStart` passes `%i`, the interface's
  name as it is, as gptpd@ and the link units do: `%I` would unescape a
  dash into a slash. The daemon keeps checking that the name is an
  interface it can use. It runs in
  the person's session, so its devices are in that session's PipeWire.
- **Ordering:**
  - `WantedBy=` and `PartOf=graphical-session.target`. default.target
    would also start it under linger and on logins that are only SSH,
    and there polkit refuses gptpd@ and the link units, and RealtimeKit
    refuses real-time priority. A desktop that never reaches the
    graphical session target doesn't start it at login; an app still
    starts it.
  - `After=pipewire.service` and `PartOf=pipewire.service`, so a
    PipeWire restart restarts the daemon and its devices. The entities
    leave the network for that moment. Later, avb-pipewire reconnects
    after a core error instead.
- **Restarts:**
  - `Restart=on-failure` replaces triib's bring_back.
  - Exits that aren't crashes have their own exit status, listed in
    `RestartPreventExitStatus=`, so they don't loop into the start
    limit: another person's daemon holds the interface, no such
    interface, or a configuration file that doesn't parse.
  - Apps run `systemctl --user reset-failed` for the instance before
    starting it.
  - `RestartSteps=` and `RestartMaxDelaySec=` need systemd 254 (Debian
    12 has 252 and warns and ignores them), so the unit uses only a
    fixed `RestartSec=`.
- **Process:**
  - `KillMode=mixed`, so the daemon ends its own helpers.
  - No hardening that implies NoNewPrivileges, which would strip
    avb-netraw's file capability. Started by systemd, the daemon always
    gets the helper with its capability. A triib started from a
    NoNewPrivileges process doesn't today.
  - It logs to the journal instead of `endpointd.log`.
- **Who starts it:**
  - An app enables and starts it when a person puts this computer on
    the network on an interface, or adds an entity there, with
    `unit::start`: `reset-failed`, then `enable --now`. A user unit
    needs no polkit. Enabled, it starts at login with no app running.
    `unit::state` tells a refusal, a missing interface and a file that
    doesn't parse apart by the exit status.
  - Whenever it runs, it runs the default entity (see "The default
    entity"), so it doesn't end by itself; `unit::disable` stops it and
    its starting at login, taking every entity on the interface off the
    network.
  - With no configuration file at all, it imports triib's (see
    "Migration"), and adds the default entity.

### One interface, one person

- One daemon per interface across people, claimed by the abstract
  socket `@avb-endpointd/<interface>`. A second person's daemon exits
  with its refusal status, saying whose holds the interface.
- While old versions can exist, the daemon binds both
  `@avb-endpointd/<interface>` and `@triib-endpointd/<interface>`. A new
  daemon then won't start beside an old triib-endpointd, and an old one
  won't start beside a new daemon. triib's `elsewhere()` checks both
  names.
- The per-person lock is per interface:
  `$XDG_RUNTIME_DIR/avb-endpointd/<interface>.lock`. Today's single lock
  per person would turn away a second instance of the template.

### Privileges, gPTP and the link

- **No capability on the daemon.** `avb-netraw` holds `cap_net_raw+ep`,
  set at install, and hands the daemon AF_PACKET sockets over a
  socketpair. It replaces plaa-netraw and triib-netraw, which run the
  same broker today. Both apps' controllers use it too.
- **Real-time:** RealtimeKit gives the stream threads round robin
  priority 15, as now.
- **gptpd:** the daemon reads `/run/gptpd/<interface>.sock` and
  `.time`. Where none answers, it starts `gptpd@<interface>.service`
  under gptpd's polkit rule, as both programs do now. polkit passes it
  from the user manager's session slice, as it does triib-endpointd now.
- **Link units:** `avb-link@<interface>.service` and
  `avb-link-reset@<interface>.service` replace plaa-link@, triib-link@
  and triib-link-reset@, with a polkit rule for the active local
  session.
  - At step 1, avb-link@ carries what triib-link@ carries then.
  - The first transmit queue gets fq_codel, whatever the system's
    default. The bench found fq there made frames arrive late, stamped
    or not; departure times wait for a card that keeps them itself.
  - Interrupt moderation is opt-in. Where
    `/etc/avb-link/<interface>.conf` holds `RX_USECS=<microseconds>`,
    avb-link@ sets the interface's rx-usecs to it, and with no such
    file it leaves moderation alone.
    - On the robotics bench, igc's default, 3, is dynamic and
      conservative: under bulk traffic it fell to about 4000 interrupts
      a second. `RX_USECS=0` took the loaded 99.9th percentile from
      about 520 us to 167-201 us, with no missed deadlines.
    - It's set only where the interface reads another value, so a
      driver that restarts its link to change it (ixgbe, where that
      turns LRO off or on) does so once. The journal says when the link
      went down. A link that was up is watched for a second after the
      change, and one that went down is waited for, up to ten seconds,
      before EEE and PAUSE are checked.
    - A driver's refusal, or a value that isn't a number, is logged and
      skipped, and the rest of the unit runs.
    - On the robotics bench, igc served a receive and a transmit queue
      on each interrupt, so rx-usecs moderated both, and it refused
      tx-usecs. The unit sets only rx-usecs and reads both back into
      the journal.
    - Every run with the file logs the value, as a change or as already
      in place, so the journal shows it's in effect after a reboot.
    - The value lasts until the driver starts again. Removing the file
      leaves it as it is; `RX_USECS=3` puts igc's default back.
  - Where `avb-shaper@` runs, avb-link@ keeps the bands it put in
    fq_codel's place.
  - The daemon retries the link unit after a refusal, as it retries
    gptpd's start. Today start_link runs once.
  - While the three names can be live, an active avb-, triib- or
    plaa-link@ on the interface counts as already run. Running it again
    would bounce a link whose EEE was on.

- **Shaping the SR classes:** `avb-shaper@<interface>.service` holds
  class A and class B each to the bandwidth its streams reserve, with a
  credit-based shaper in the kernel (AVB Core 3.4). It is off until
  someone enables it:

      sudo systemctl enable --now avb-shaper@enp5s0

  - It splits the queue avb-link@ sets into three bands, sent in strict
    order: class A, class B, then everything else through fq_codel as
    before. AVTP frames go to a class's band by the priority in their
    VLAN tag, so frames from any program here are shaped.
  - The daemon tells it, over `/run/avb-shaper/<interface>/socket`, what
    the streams with a listener reserve: its own, and those of programs
    sharing the port. The rate goes up before a stream starts and comes
    down after it stops. As a switch moves a class to another priority,
    the band follows.
  - A class that reserves nothing has no filter, so AVB Lite's streams,
    which MSRP doesn't reserve, go with everything else.
  - It refuses more than 75% of the link for both classes, or both on
    one priority. The classes then go unshaped and the daemon's log says
    why. They also go unshaped while no daemon is connected.
  - Every 5 s the daemon tells it again, and it puts the bands back if
    something else replaced them.
  - Each class's shaper is the kernel's `sch_htb` with one class, which
    gains credit at the reserved rate, spends it as a frame leaves and
    waits while it is below zero. The kernel's own `sch_cbs` counts
    credit in whole octets and drops the fraction each time any frame
    passes, so beside other traffic it sends a class too slowly and its
    frames pile up.
  - A class may save credit for 125 us, as the kernel's timer can release
    a frame late.
  - It runs as root with only CAP_NET_ADMIN. Any program on this computer
    may connect to it, as any may open raw sockets through avb-netraw.
  - Starting or stopping it replaces the queue, which can lose the frames
    waiting there. Stopping it puts fq_codel back.

## Files

### Configuration

`$XDG_CONFIG_HOME/avb-endpointd/<interface>.toml`, one per interface.
It is triib's `entities.toml` with these changes:

- The interface comes from the file's name. `interface` and the restart
  when it changes go.
- Each entity names its model (below). One is the default entity
  (below); any app, or a person by hand, adds and removes the others,
  which belong to no app.
- Every entity carries an explicit `instance`. Today an entry without
  one takes its place in the list, so one app removing an entry above
  another's would change the other's entity ID. The daemon writes the
  instances in as it imports or first reads a file.

Rules for changing it:

- **Locking:** every change, by either app or the daemon, goes
  through `config::edit`, which holds an flock on
  `<interface>.toml.lock` beside the file from reading it to writing
  it back, and only for that edit. It writes every instance down and
  writes only where something changed. Reading alone takes no lock, as
  every write replaces the file whole. This is not the daemon's
  instance lock in `$XDG_RUNTIME_DIR`, which it holds for its whole
  life. The edit lock is a separate file because the write replaces the
  configuration file's inode. Without it, an app writing a stale copy
  loses another writer's change.
- **Writes** are by atomic rename.
- **What the daemon writes:** only a stream's format, transit time,
  clock source, mappings and binding, into the file's stream of the
  same direction and name. It leaves the rest of each stream as the
  file has it, so an app's change the daemon hasn't read yet isn't lost.
  The names controllers give are kept too: a stream's as its `label`,
  the entity's `group`, and every other descriptor's in its `names`.
  The default entity's pool streams, which the file doesn't list, have
  theirs there as `POOL_TALKER`, `POOL_LISTENER` and `POOL_CAMERA`, by
  their place in the pool, so they stay put as streams are added.
- **Change detection:** the daemon watches the folder with inotify,
  which catches writes within one timestamp tick that the mtime check
  misses. It keeps the two-second check as a fallback.
- It applies entity changes in place, as now.
- While a controller holds an entity's lock, a change to that entity
  waits until it lets go, and so does any change the daemon must start
  again for, as starting again would drop the lock.

### Status and meters

- **Status:** `$XDG_RUNTIME_DIR/avb-endpointd/<interface>.toml`,
  rewritten every two seconds, as triib's now:
  - the process, gptpd's state and the clock;
  - each entity, with its model and whether it shows the generic model,
    whether it is the default, and whether it is held off the network
    because another program here advertises its entity ID, and each
    stream;
  - each stream's state as plaa shows it now: sending or waiting for a
    listener, listening, bound or unbound, and while it doesn't run,
    `blocked` with why: the link unit, no link, gptpd starting, no
    gptpd, gptpd refused, no PTP hardware clock, or no virtual device.
    Another person's daemon holding the interface shows in the unit's
    state instead, as this person's daemon then doesn't run;
  - while a stream runs, `audio_error` where its audio device fails it:
    the device not opening as the stream started, as "default" with no
    microphone, or its stream stopping after, as a headset unplugged.
    An output then sends silence and an input plays nowhere until it
    starts again, and the journal says so once ("<entity> <stream>:
    <error>, sending silence" or "..., playing nowhere"). The text is
    the device's own, to show; the stream's direction says whether it
    is the microphone or the speaker. An underrun or a route PipeWire
    changed is no error.
- **Meters:** `$XDG_RUNTIME_DIR/avb-endpointd/<interface>.meters`,
  written every 50 ms while an app touches `<interface>.meters-wanted`,
  as triib's now.

### MAAP and sharing

- **MAAP:** the daemon takes one block of 32 addresses for all its
  talkers, a slot per output, as now. It doesn't keep them across runs.
  Listeners take the destination from ACMP and MSRP.
- **Sharing:** the avb-mrp sharing socket,
  `$XDG_RUNTIME_DIR/avb-mrp-<interface>.sock`, is served as
  triib-endpointd serves it now, for any other program that reserves on
  the port.

```toml
# ~/.config/avb-endpointd/enp2s0.toml
avb_lite = "auto"

[[endpoint]]
instance = 112            # 0x70: plaa's entity ID, kept
default = true
model = "avb-endpointd"
name = "linux-desktop"

[[endpoint.stream]]
direction = "out"
name = "Playback"
channels = 2

[[endpoint.stream]]
direction = "in"
name = "Listen"
channels = 2

[[endpoint]]
instance = 0
model = "triib"
name = "Host entity 1"
# streams as triib writes them now
```

A top-level setting a version doesn't know, as a newer version's, is
written back as it was by every edit from main after 0.3.5 on. 0.3.5 and
earlier drop it: triib's 0.3.4 CLI dropped 0.3.5's
`new_stream_id_on_change` this way. An entity's, its call's and a
stream's settings a version doesn't know are kept the same way from
0.6.0 on. Earlier versions drop them: plaa 0.7.1, built on
avb-endpointd 0.4.1, dropped a camera output's `capture` and
`unmuted_by` this way.

### The default entity

One entity on each interface is the default, `default = true`: this
computer on the network for any app (the user, 2026-11-09).

- **Always there:** it runs whenever the daemon runs. The daemon makes
  it from its default values where the file lacks it, as it first
  starts, and again at once where a person removes it by hand.
- **Its default values:** instance 0x70, plaa's entity's before it, so
  the bindings controllers made to plaa's entity by entity ID and index
  carry over, or the lowest free instance where another entity takes
  0x70; named for the computer's host name; avb-endpointd's model; a
  2-channel "Playback" output 0 any app plays into and a 2-channel
  "Listen" input 0 any app records from, each with its virtual device,
  `avb-<entity id>-out-1` and `-in-1`.
- **No app removes it:** `config::edit` keeps it, whatever an app's
  change does to the list, even replacing the whole list, as triib's
  preset restore does. An app or a controller may rename it or change
  its streams' settings. No app makes another entity the default.
- **The others** belong to no app: any app, or a person by hand, adds,
  changes and removes them. The daemon's own write-back merges into
  the current file by instance, under the lock.
- **One entity ID, one entity:** where another program on this computer
  advertises the entity ID of one of the daemon's entities, as an older
  plaa running its own entity at 0x70 does, the daemon holds that
  entity off the network, without a departing message, until the other
  departs or its advertisement runs out. The status marks it held.
  Before its entities first advertise, the daemon asks for their IDs
  with a targeted ENTITY_DISCOVER and waits 1.5 s, as an entity answers
  within half a second, so it finds such a program before it says
  anything itself: otherwise a listener bound to the other entity
  would see its talker seem to restart. `scripts/smoke/held.sh` tests
  it in a namespace.

### Models

Each entity's identity in AEM comes from a model file an app's
package installs, or avb-endpointd's own for the default entity, `/usr/share/avb-endpointd/models/<model>.toml`:

- the vendor and model names;
- the firmware version, from the app's package version;
- the logo images.

```toml
# /usr/share/avb-endpointd/models/plaa.toml
vendor_name = "Scramble Tools"
model_name = "plaa"
firmware_version = "0.6.0"    # the daemon's when left out
logo = "plaa.png"             # beside the file
vendor_logo = "scramble-vendor.png"
```

The daemon looks in `avb-endpointd/models` under `$XDG_DATA_HOME`, then
each of `$XDG_DATA_DIRS` (`/usr/local/share`, `/usr/share`), so a dev
build's model can sit in `~/.local/share`. Logos are PNG files, square,
128 pixels a side, of at most 64 KiB.

A model file gives no entity model ID. The daemon makes every one as it
makes triib's now, `DEVICE_MODELS` with a 24-bit hash whose bit 16 is
always set. The hash covers the streams, the daemon's own revision, and
the model file's names and logos:

- The model ID changes whenever what controllers cache under it does, as
  AEM asks: an edit to an entity's streams, or another model. Controllers
  cache an entity's descriptors by its model ID, so a pinned ID would go
  stale.
- The firmware version stays out of the hash. Controllers read it again
  at each enumeration, as la_avdecc (and so Hive) keeps it with the
  entity's dynamic state, so a new version shows without a new model ID.
  Hashed, every release, and every rebuild whose version names a commit,
  would make each controller read the whole model again for nothing.
- Two entities with the same streams but different models get different
  IDs, though both use the one family.
- All the daemon's model IDs stay in the one registered family, the
  values of the registry's entity model pool (`8C:1F:64:36:C0:xx:xx:xx`)
  with bit 16 set, which `is_device_model` checks. A base for each
  model would need a new pool, and would leave fewer bits for the hash.

Each identity moves out of the daemon's code and into its app's file:

- triib's: today's model name, LOGO and VENDOR_LOGO;
- plaa's: what plaa's entity shows now ("Scramble Tools", "plaa",
  plaa's and the vendor's logos).

plaa's entity therefore takes a new model ID, in place of
`0x8c1f6436c0200005`. The daemon serves its own descriptor tree for
it, which differs from plaa's own.rs, such as in media clock inputs as
clock sources and dynamic input mappings, so controllers must read it
afresh. That costs a read of the new model once. plaa's entity ID
(instance 0x70) stays, and so does every binding by entity ID and
stream index. Its stream ID follows the daemon's rule. When plaa moves
onto the daemon, it tells the ESP session that the model ID and the
stream ID change, and the registry retires plaa's model block.

A model the daemon can't find, or can't use, falls back to a generic
one, "Scramble Tools" and "avb-endpointd entity" with the vendor logo,
and the status says so.

### Entity IDs

The daemon derives IDs as triib-endpointd does:
`mac[0..3] | 0xff | instance | mac[3..6]`. plaa's entity is instance
0x70 today with the same rule, so it keeps its ID. Controllers' saved
bindings to it, the ESP bench's among them, go on working. Its stream
ID follows the daemon's rule. Listeners and controllers bind by entity ID
and stream index, not by stream ID.

## Audio devices

As triib-pipewire makes them now, moved out of triib as
`avb-pipewire`:

- **Nodes:** an `Audio/Sink` per stream output and an `Audio/Source`
  per stream input. Each is a follower node with F32 samples, AUX
  channel positions and `node.virtual = true`.
  - The description is "<entity name> <stream name>".
  - `node.name` becomes `avb-<entity id>-out-<n>` or `-in-<n>`, from
    today's `triib-` prefix. It is stable from then on, so WirePlumber
    returns an app's stream to its device after the daemon or PipeWire
    restarts.
  - From step 2 it carries `node.network = true`.
- **Lifetime:** a device exists while its entity runs, whether or not a
  listener is connected, so an app can pick it at any time.
  - With no listener connected, what plays into a playback device is
    dropped past four times its margin.
  - With no talker bound, a recording device gives silence and counts
    an underrun.
  - A talker that starts drops what waited.
- **Clock:** the device runs on PipeWire's graph clock. The stream side
  converts to gPTP's clock and the stream's rate, the ratio steered by
  the buffer's fill, as now, with a 10 ms margin.
- **Rate changes, from step 2:**
  - Each device runs at one fixed rate, the graph's `default.clock.rate`
    (normally 48 kHz).
  - When a controller changes a stream's rate, the daemon restarts only
    that talker or listener, whose shared source or sink already
    converts rates. Apps playing into the device stay connected.
  - Before step 2, a rate change dropped and recreated every device.
  - The conversion interpolates cubically with no low-pass filter. That
    is fine for 48 kHz up to 96, but would alias taking a 96 kHz device
    down to a 48 kHz stream. That is one more reason to keep the devices
    at the graph's rate.

## App rings

Apps reach the network through the daemon's PipeWire devices (the user,
2026-11-08). For an app that needs a few milliseconds each way and each
block's presentation time, such as a voice agent cancelling its echo
and timing a barge-in, a stream can instead have a ring: memory the
daemon shares with the app, which the stream's talker or listener
thread reads or writes one frame's block at a time (the user,
2026-11-12, with lanears its first app). The daemon stays the only MRP
participant and the only sender.

```toml
[[endpoint.stream]]
direction = "out"
channels = 2
audio = "ring"
ring_frames = 16384   # a power of two, 4096 to 262144; 16384 if left out
```

- **Samples** are the wire's, as 32-bit words in this computer's byte
  order, with nothing resampled, converted or buffered between: a
  32-bit format's exactly, every bit, so a channel of flags passes as
  it is; a 24-bit or AM824 format's in the high 24 bits; a float's
  scaled. A ring has its stream's configured channels. A format of
  fewer fills its first ones, the rest silent, and one of more gives
  it its first.
- **Each block** has a record: its first frame, its presentation time,
  its frames and what happened to it. Inbound: late, early, frames
  missing before it, no gPTP time, an mr change, a restart. Outbound:
  queued audio, silence for want of it (dry) or on purpose (idle), left
  out as too late, taken by no destination. The ring doesn't depend on
  the SR class or the block size.
- **Outbound,** the app queues frames ahead of the talker. After the
  queue ran dry, a write lands a lead ahead, 2 ms unless the app sets
  another. It can write over frames still queued, as for a fade, end
  the queue at a frame, or drop it all at once. Frames already sent
  still play at their presentation times, up to the stream's max
  transit time later.
- **The threads** take no lock and make no system call for a ring,
  but the eventfd they write as their stream passes each multiple of
  the frames the app asked for.
- **Lifetime:** a ring is made when its stream is configured and kept
  while it is. Its talker or listener starting, stopping or changing
  format starts a new generation, and the app stays attached. With no
  app attached, an inbound ring goes on filling and an outbound one
  sends silence, so its stream stays bound while the app restarts.
  When the stream goes, an attached app hears so.
- **Attaching:** the app connects to
  `$XDG_RUNTIME_DIR/avb-endpointd/<interface>.app`, a packet socket,
  and asks for a stream by its entity's instance and its place among
  the entity's inputs or outputs. It gets the ring's memory, sealed
  against resizing, and its eventfd. A ring has one attachment at a
  time, which lasts while the app's connection does. Of what the app
  writes in the ring, the daemon reads only the queue's bounds and the
  wake interval, and trusts neither for where it reads or writes.
- **The client** is `avb_endpointd::ring`, behind the `ring` feature,
  which adds libc to the crate's own serde and toml.
- **Binding** (the user, 2026-11-15, for lanears): an app with no
  controller of its own binds its streams on the same socket, naming
  its stream as it does to attach, and the other device's stream by
  entity ID and index. An input is bound to a talker as the daemon's
  controller's BIND_RX given to the entity here, at once, and kept in
  the configuration as any controller's binding is. A listener is bound
  to an output by the daemon's controller over the network, and the app
  waits for its answer. An output's first bind starts the controller
  where the configuration doesn't run it, and it may take 3 s to find
  the listener. The app may name a format to set first, one the stream
  offers: a Milan listener binds to a talker of another format and gets
  no media. Unbinding undoes each. A listener the controller has read
  bound to another talker is left be, either way, as another
  controller's; the app hears whose. The app can also ask what an input
  is bound to, or which listener the controller has read bound to an
  output. A controller that only apps' binds started releases no
  device's listeners, as one running for the network devices does.
  Released in avb-endpointd 0.3.2.
- **An app's own entity** (the user, 2026-12-11, "build the lanears
  API too", so lanears installs with no file to edit):
  `App::entity(app, name, streams)` makes the entity `app` owns, named
  `name`, with `streams` as rings, and answers once it runs with its
  rings made: its instance, entity ID and each stream's place, in the
  order asked. The daemon keeps it in the file like any other, with
  `app = "<app>"`, which it finds it by, so a controller's rename loses
  nothing. An entity named `name` that no app owns, the default aside,
  becomes the app's, keeping its instance and entity ID. The app's
  streams of each way are the entity's first, in order: those it has
  take the app's name, channels and `ring_frames` at each ask, and the
  rest are added after them, so no stream moves. A stream's `format`
  counts only as it is made, so a controller's change stands. A change
  to an entity's streams starts all of them again, briefly, so an app
  asks for every stream it may use at once. Asking again for an entity
  as it is changes nothing. `App::remove_entity(app)` takes it away, as
  on uninstall. An entity that doesn't start in 10 s is refused.
- **The network:** `App::entities()` lists the entities the daemon's
  controller has read whole: entity and model ID, name, vendor and
  model names, MAC, whether this computer advertises it, and each
  stream input's and output's index, name, kind (audio, video or
  clock), current format, the formats it offers, its channels and, for
  an input, the output it is bound to. The first ask starts the
  controller where it isn't running and answers once it has had 3 s to
  read the network. `App::watch()` opens a connection of its own that
  tells each entity already read as arrived, then those that arrive,
  change (a name, format or binding) and depart, at most each 100 ms;
  its descriptor polls. A watch that falls behind is closed, and the
  app watches again.
- **The messages** for these are TOML after a kind octet, `T` asked and
  `S` answered, and the version, with 64-bit numbers as hex text. A
  daemon without them answers the bad request it always has, which the
  client gives as `Error::Unsupported`; `features` lists `app-entity`
  and `app-network` where they are.
- **Later on the same socket:** vendor-defined CONTROLs and Scramble
  OUI vendor-unique AECP for an app's entity.

## Video inputs

A controller connects a camera, such as Scramble's ESP camera, to this
computer as it connects any talker: to a video input on one of the
daemon's entities (the user, 2026-12-02, "Video listener + autostart").
It is off by default.

```toml
[[endpoint.stream]]
direction = "in"
name = "Video"
channels = 0
video = true
camera = true    # also a PipeWire camera, for MJPEG; off when left out
```

- **Adding one:** an app turns it on for the default entity with
  `EndpointConfig::add_video_input` inside `config::edit`, which adds
  "Video" where the entity has no video input. The running daemon reads
  the file again and re-advertises the entity: its model ID changes, so
  controllers read it again; its entity ID and other streams stay.
- **Its place:** each way's video streams come after the rest, the
  default entity's pools included, so an input controllers bound by
  index never moves. Apps find it by its formats or the status's
  `video`, not by index, as the pools' sizes differ between files.
- **Formats:** H.264, then progressive MJPEG 4:2:0 and 4:2:2 at 640x480,
  800x640, 800x800, 800x1280, 1280x720, 1280x960 and 1920x1080. A video
  stream suits a listener only in the very format its talker sends, so
  a controller sets the input to the talker's format before binding.
- **What it isn't:** it has no channels, no audio port, clusters or
  maps, no virtual device and no ring; it is never a clock source and
  never sets the audio unit's rate. The entity says VIDEO_SINK for it.
  Outputs take video too, as the next section has it.
- **Binding:** any controller's CONNECT_RX binds it, kept in the file as
  any binding is. While it is bound and its talker advertises, the
  daemon declares Listener Ready on the port, and withdraws it on
  unbind. The port's one declaration for a stream counts our inputs on
  it and the programs sharing the participant that listen to it, so an
  app listening to the same stream and the input never withdraw each
  other's.
- **Pictures:** the daemon counts the stream's frames for the AEM
  counters (frames received, sequence mismatches, locked and unlocked),
  the 30 s journal line and the status. An app takes the pictures off
  the port itself with avb-stream's `cvf::receive`, holding its own
  declaration through the shared participant: plaa shows the stream the
  video input is bound to.
- **A camera** (the user, 2026-12-02, "MJPEG only"): with `camera = true`
  as well, off by default, the input shows its MJPEG stream on a
  PipeWire camera while it listens: its talker's camera where the file
  shows one (below), else one of its own. Each picture is put back
  together and passed on as it came, when it is due, with no decoding;
  an H.264 stream has no camera, and the input counts its frames.
- **A dump** (the user, 2026-12-03, for testing a video talker): with
  `dump = "<folder>"`, off by default, the input writes the pictures it
  takes to a new file in that folder each time it starts listening,
  made as the first key picture comes and named after the input and the
  time in UTC, as `Video-20261203T081500Z`. The pictures' codec, not the
  input's format, decides the file: a clip with each picture at the
  time it shows (the user, 2026-12-03, "Yes, go ahead"), so a player
  shows it at the pace it was sent. H.264 goes in an `.mp4` from that key
  picture, MJPEG in an `.mkv`.
  - **The times:** each picture's presentation time on this computer's
    clock, as its stream's timestamps say, or where gPTP gives none, the
    moment it came; counted from the first picture's.
  - **Cut short:** both are written in pieces of about a second that
    stand alone, a fragmented MP4 (its header first, then a fragment
    each second or key picture) and Matroska clusters each written
    whole, so a file cut short by a crash plays up to its last whole
    piece. A clip finished as the input stops listening, or as its files
    reach their limit, says its length, and an `.mkv` where each cluster
    is, for seeking.
  - **The muxers are the daemon's own,** in `avb_endpointd::mux`: the
    crates' MP4 writers put the header last, so a file cut short doesn't
    play, and FFmpeg would be a library on every computer that dumps.
  - **As they came,** with `dump_raw = true` as well, off by default:
    H.264 as an Annex B `.h264`, MJPEG as a `.mjpeg` of each JPEG after
    the last, as the smoke test compares byte for byte. The example
    `dump_mux` puts such a file in a clip, from the `.csv` beside it.

  Beside each clip, a `.csv` has a line per picture: its number, when it
  came (UTC, ns), how long before it was due (ms; negative where late),
  its size, whether it is a key picture, and the frames received, lost
  and pictures dropped so far. A dump's files take `dump_limit_mb` (512)
  at most together, pictures past it left out; anyone may read the
  files, as a root daemon writes them. The status's stream has `dump`
  with the clip, pictures and bytes so far. A dump takes the place of a
  camera.
  - **A dump listener on another computer,** as one is run for testing a
    talker (the esp dev host, 2026-12-03, as root through systemd-run
    with its own `--config`): it is a whole daemon, so two things come
    with it. Where the port has PAUSE or EEE on, it runs avb-link@ on
    the interface, as on any port it runs, turning both off and setting
    one transmit queue; the link drops for a few seconds and gPTP loses
    its grandmaster for a few more, before any stream is bound. Run it
    a little ahead, or on a port already set so. The settings stay until
    the next boot; avb-link-reset@ only takes the link down and up, and
    restores nothing. And beside the entities its file lists, it runs
    the computer's default entity, named after its host name, with
    devices only where a PipeWire session runs: none under root on a
    headless host. Controllers see it until the daemon stops.

- **Versions:** an avb-endpointd before the one that brought video reads
  a stream's `video` as nothing, and makes it an audio input with a
  virtual device. The status's `version`, new with video, tells an app
  the daemon knows it; a status without one is older.

### Cameras

Every video talker on the network that offers MJPEG can be a camera
here, listed whether or not anything streams, and connected only while
an app shows it (the user, 2026-12-02, "Yes, as recommended"). It works
as the sources do.

```toml
cameras = "all"         # or "pinned", the default: only those pinned
camera_listeners = 2    # the default entity's video listeners for them

[[camera]]              # a pinned camera, by a person or as first used
entity = "0x8c1f6436c1800000"
output = 2
name = "esp-cam Video Stream Out"
```

- **Off by default:** "pinned" with nothing pinned shows none, and the
  default entity then keeps no camera listeners. With any to show, it
  keeps `camera_listeners` (2) video inputs, "Camera 1" on, after its
  other inputs, so none bound by index moves; turning cameras on or off
  restarts the default entity with them, as its model changes.
- **One camera per video talker output,** a PipeWire Video/Source of the
  camera role, `avb-cam-<entity id>-out-<output>`, described "<device>
  <stream>", of the lowest priority, so it is never the default camera.
  It offers each MJPEG size the talker offers, each one fixed format,
  the talker's current first. A talker offering H.264 alone has none.
  - What shows it, by the apps' source: GNOME Snapshot, and Chrome and
    Firefox once their PipeWire camera setting is on (WebRtcPipeWireCamera,
    `media.webrtc.camera.allow-pipewire`); both read V4L2 cameras alone
    by default. OBS takes raw pictures alone.
- **Connecting.** When an app opens a camera and settles a size, the
  daemon takes a free camera listener and binds it to the talker at that
  size, as its own controller, which other controllers see; the
  listener reserves the stream, and its pictures go to the camera. A
  talker sending another format, H.264 say, is first set to MJPEG of
  that size (SET_STREAM_FORMAT), which a talker refuses while its stream
  runs for another listener. Used once, a camera is pinned, remembered.
- **Letting go:** 10 s after the last app closes it, shorter than the
  sources' 30 s as video takes far more of the network, the daemon
  unbinds its listener, and sets a talker it switched back to the format
  it had, trying again while the stream winds down. A stop sets them back
  once, which a talker still streaming refuses.
- **Already listening:** a talker another of the daemon's video inputs
  listens to, as a controller bound it, takes no camera listener; that
  input shows its pictures on the camera.
- **Failing:** a talker refusing MJPEG, a size it doesn't offer, or a
  stream that fails, for want of bandwidth say, puts the camera in
  PipeWire's error state, with why, which apps show as a camera they
  can't open; the status says the same. It is made again once no app
  shows it.
- **Status:** `[[camera]]` entries list each camera found, whether shown
  or pinned, its node, sizes, current format, state (idle, connecting,
  connected, no-listener, unavailable with `why`, offline) and, pinned
  and gone, offline.


## Video outputs

An app such as plaa can send a camera's pictures to the network from a
video output on one of the daemon's entities (the user, 2026-12-03,
"add video talker ability to plaa"). The daemon describes and reserves
the stream; the app sends the pictures itself, as an app takes a video
input's off the port. Off by default.

```toml
[[endpoint.stream]]
direction = "out"
name = "Video"
channels = 0
video = true
formats = ["0x030200800000a05a", "0x0302010000000000"]   # H.264 alone when left out
interval_frames = 1                                       # 1 to 4; 1 when left out
wake = "dbus:run.plaa"                                    # the app that sends it
```

- **Adding one:** `EndpointConfig::set_video_output(Some(formats))`
  inside `config::edit` adds "Video", or sets what it offers, and gives
  a new one the `wake` the entity's inputs have; `None` takes it away.
  Like a video input, it comes after the outputs, pools included.
- **Formats:** those the app can send without coding the pictures
  again, the first current until a controller picks another: H.264, or
  progressive MJPEG of a size a multiple of 8 up to 2040 (RFC 2435's
  limit, so a 2560x1440 camera sends H.264 alone). A format a listener
  here wouldn't read is left out, with a journal line; with none left,
  it offers H.264. A controller's SET_STREAM_FORMAT is taken only while
  no listener is ready, and kept in the file.
- **Its reservation:** class B, whatever the format, at priority 2 on
  VLAN 2, or the priority and VLAN the network declares for class B:
  frames of up to 1500 octets of AVTP, `interval_frames` (1) each
  250 us interval, about 49 Mbit/s each; max transit time 50 ms unless
  a controller sets another. The daemon declares its Talker
  Advertise whenever the output is configured, as it does for audio.
- **The status** tells the app what it may send: the stream's `talker`
  has `stream_id`, `destination`, `vlan`, `pcp`, `class`,
  `max_frame_size`, `interval_frames`, `transit_ns`, `format`, `ready`
  (listeners ready, here and through the bridges) and `failed`. Its
  `state` is "streaming" while one is ready, when the app sends, and
  "waiting" otherwise. The app paces to what the status says: at most
  `interval_frames` frames each interval of its class, each at most
  `max_frame_size` octets of AVTP, so its payloads take
  `max_frame_size` less 24, and 4 more for H.264's timestamp; each
  picture presented `transit_ns` after its capture, and `video_lag_ns`
  later where the output has one. `features` lists `video-output`.
- **Its offset:** `video_lag_ns` on the output, which
  `EndpointConfig::set_video_lag` sets as avb-media's `set_video_offset`
  asks, is how long after its capture a picture goes to the MAC. The app
  presents a coded picture that long plus `transit_ns` after its
  capture, and sends a raw picture's first frame that long or 40 ms
  after it, whichever is later. The output's VIDEO_CLUSTERs state it as
  their path latency (Basic Video BV-41), the raw one at least 40 ms
  (BV-52), and change in place with it.
- **What the daemon does and doesn't:** it answers controllers for the
  output, its formats, stream info and max transit time, and wakes the
  output's `wake` as the first listener gets ready. It sends no frames
  for an app's output, so its counters for the output count none. An
  output with a `capture` is different: the daemon sends its camera (see
  below).
- **Not in AVB Lite:** a port running AVB Lite leaves the output idle.

### Sending a camera

The daemon can send a V4L2 camera from a video output itself, so a call
app such as foon needs no sender of its own (the user, 2026-12-11,
"endpointd now"). Off by default.

```toml
[[endpoint.stream]]
direction = "out"
name = "Video"
channels = 0
video = true
capture = "/dev/v4l/by-id/usb-Anker_PowerConf_C200_Anker_PowerConf_C200_ACNV9P1D43346732-video-index0"
muted = true                      # until an app turns it on
unmuted_by = ["dbus:run.foon"]    # the apps holding it on, or "always"
held_off_by = ["dbus:run.foon"]   # the apps holding it off, whatever has it on
video_lag_ns = 12000000           # pictures due this much later; none when left out
```

- **Setting it:** `EndpointConfig::set_video_capture(Some(device))`
  names the camera by its /dev/v4l/by-id path. It adds the video output
  where there's none and starts it muted. Naming the same camera again
  changes nothing. Naming another keeps who has it on or off and the
  format chosen, where the new camera offers it (plaa, 2026-12-11), and
  `None` takes the camera away.
- **Turning it on:** `set_video_unmuted(Some("dbus:<name>"), true)` adds
  an app to `unmuted_by`, and `false` takes it off. The camera stays on
  while any app holds it and mutes when none is left.
  `set_video_unmuted(None, true)` keeps it on with no app ("always"),
  and `(None, false)` takes "always" away, leaving each app's, so
  turning sharing off cuts no call (plaa, 2026-12-11). A file saying
  `muted = false` with no list stays on too.
- **Holding it off:** `set_video_held_off("dbus:<name>", true)` adds an
  app to `held_off_by`, and the camera is muted while any is listed,
  whatever `unmuted_by` says, "always" included; `false` lets go. A call
  app holds it off while its camera is off in a call, so sharing it
  stops too (the user, 2026-12-11, "yes, go with option 1"). "always"
  holds nothing off. The journal says "<entity> Video: held off by
  dbus:<name>" and "no longer held off by dbus:<name>".
- **Apps that go:** the daemon watches the session bus for each app
  holding a camera on or off. It drops an app as soon as its bus name
  loses its owner, or after two checks 2 s apart find no owner, taking
  it off `unmuted_by` and `held_off_by` in place and in the file. A hold
  off stays while the entity's call is under way, its Call input bound
  and frames arriving, so a call app that dies with its camera off shows
  the caller nothing; it goes once the call ends, the journal saying
  "<entity>: dbus:<name> is gone, its hold off kept until the call
  ends".
- **Formats:** 1280x720 MJPEG in 4:2:0 (RFC 2435's type 1) first, which
  every call endpoint takes, then H.264 where the camera has it, at its
  largest size up to 1920x1080. `formats` limits these to the ones it
  lists. A camera that isn't plugged in when the entity starts offers the
  MJPEG alone.
- **The pictures:** the camera opens while a listener is ready and the
  output is unmuted, and closes otherwise; the Talker Advertise stays
  declared throughout. H.264 goes as the camera codes it, starting at a
  key picture, with the SPS and PPS ahead of each key picture. The
  camera's own 1280x720 MJPEG goes as it is where its pictures are type 1
  with JPEG's suggested Huffman tables. Otherwise the daemon codes each
  picture from the camera's raw YUYV, or by decoding its MJPEG, scaled to
  fit 1280x720 with black bars where the shape differs. The quality of
  coded pictures follows what the reservation carries.
- **Timing:** each coded picture's last frame goes to the MAC by its
  offset after its V4L2 capture time, and it's due the max transit time
  (50 ms) after that. The offset is `video_lag_ns`, which a call app sets
  for lip sync, or one picture's time plus the time from capture to coded
  where that's later. A stream allows the most coding time the stream
  before it took, or 40 ms before one has run, and keeps its offset while
  it runs: a change to `video_lag_ns` starts it again. The VIDEO_CLUSTERs
  state the offset (Basic Video BV-15, BV-40, BV-41). H.264 carries no
  `h264_timestamp` yet: apps built on avb-stream before 0.7.1 take it for
  the presentation time, so the 90 kHz capture time (BV-12) waits until
  the released apps read the AVTP time alone.
- **What doesn't fit:** a picture that needs more frames than the
  reservation carries in a picture's time, or whose last frame would go
  after its offset, is left out whole and counted. After one, H.264 waits
  for the next key picture.
- **No wake:** an output sending a camera wakes no app.
- **One format for all:** while the output streams to anyone it keeps
  its format, refusing another (Milan, 5.4.2.7), and a new listener
  follows it. avb-media, which plaa and foon bind through, changes it
  only for a call's bind: it unbinds the other listeners, sets the
  format, binds the call, then binds the others again, each in its own
  format that takes the new one (the user, 2026-12-11, "Yes, build
  both"). Any other bind, or a format asked alone, leaves it as it is.
- **Seeing it here:** while a video output has `capture` and PipeWire
  runs, the daemon lists a camera for this computer's apps, "<entity>
  <stream> (self)", PipeWire node `avb-<entity ID>-self-<output, from
  1>`, so a call app can show its own picture (the user, 2026-12-11,
  for foon). It shows each MJPEG picture the output sends, put back
  together as a listener would, while an app shows it. Opening it opens
  no camera: it shows nothing while the output is off or sends H.264,
  as when a controller moves it to H.264 for a call.
- **The status:** the stream has `capture` (`device`, `state` "off",
  "idle" or "sending", `mode`, `encoded`, `pictures`, `dropped`,
  `self_view`),
  `capture_error` where the camera can't be sent, `unmuted_by`,
  `held_off_by` and `video_lag_ns`. `[[local_camera]]` lists the computer's cameras:
  `device`, `card`, the `formats` an output sending it offers, `modes`,
  `encoded_only` and `in_use`, and once known its H.264's
  `h264_profile` (such as "Constrained Baseline 4.0"),
  `h264_profile_idc`, `h264_constraints`, `h264_level_idc` and
  `h264_call_ready` (Constrained Baseline at level 4.0 or lower, as calls
  need). `features` lists `video-capture`, `video-self-view` and
  `held-off`.
- **H.264 profiles:** only a camera's SPS says its profile and level, so
  the first time an output names a camera in `capture`, the daemon
  streams the camera's H.264 for up to 2 s (the user, 2026-12-11, "Yes,
  probe once" and "Only named cameras"), never while sending it. A camera
  no output names is never opened to stream. The answer goes in
  ~/.local/state/avb-endpointd/cameras.toml,
  which the user's daemons share, keyed by the camera's USB vendor,
  product, serial and firmware and the mode probed. Another camera, new
  firmware or another mode is probed again. A failed probe is tried once
  more at the next start, and sending H.264 fills in what a probe
  missed.
- **plaa's Send a camera:** a video output still offering an app's
  formats with no camera, as plaa's Send a camera left it, becomes a
  `capture` of the camera plaa.toml's `camera` names, or else of the only
  camera here, muted with no app holding it (the user, 2026-12-11,
  "Start muted").

### Sharing a microphone

The Mic output sends a microphone to whoever binds to it while an app
turns it on, as plaa's Mic Sharing does (the user, 2026-12-11). Off by
default: an entity has none until an app adds it.

```toml
[[endpoint.stream]]
direction = "out"
name = "Mic"
channels = 2
audio = "default"                 # or "pipewire:NODE=<node name>"
mic_sharing = true
muted = true                      # until an app turns it on
unmuted_by = ["always"]           # the apps holding it on, or "always"
held_off_by = ["dbus:run.foon"]   # the apps holding it off
```

- **Adding it:** `EndpointConfig::set_mic_sharing(Some(device))` adds it
  off, named "Mic", with two channels at 48 kHz in class A first; its
  formats include class B's, which a controller picks for an app on a
  Mac, whose own AVB keeps class A to itself. A mono microphone fills
  both channels. Another device keeps who has it on or off, and `None`
  takes it away. It comes after every other output, so adding it moves
  none that a controller bound by index.
- **On and off:** `set_mic_unmuted` and `set_mic_held_off` take the
  same arguments as the camera's and work the same way, apps that go
  included: a hold off stays while the entity's call is under way.
- **The microphone:** it opens only while a listener is ready and the
  output is on, and closes as it mutes, the stream going on bound and
  reserved with silence, so the microphone is open only while someone
  hears it. A call output, by contrast, reads its microphone while muted.
  The journal says "<entity> Mic: opens the microphone" and "closes the
  microphone".
- **The status:** the stream says `mic_sharing`, `muted`, `unmuted_by`
  and `held_off_by`. `[[local_microphone]]` lists what `device` can be:
  "default" first, then, while the daemon runs PipeWire, each device's
  microphone PipeWire has, as `pipewire:NODE=<node name>` with its
  description as `card`. Through PipeWire, it never takes the hardware
  from other apps. `features` lists `mic-sharing`.

## Waking an app

An input can wake an app as it starts listening, so the app need not
start at login to show what a controller connects here (the user,
2026-12-02, "wake plaa on connect"); a video output wakes the app that
sends it as its first listener gets ready. Off by default.

```toml
[[endpoint.stream]]
direction = "in"
name = "Video"
channels = 0
video = true
wake = "dbus:run.plaa"     # or "unit:<name>.service"
```

- **When:** each time the input starts listening, bound by any
  controller and its talker advertising, so a binding kept in the file
  to a device that is off wakes nothing until its stream comes; no more
  than once every 10 s for an input, and with a journal line.
- **`dbus:<name>`:** the app owning that well-known name on the session
  bus, which the bus starts where it isn't running, is asked for its
  "avb-connected" action (`org.freedesktop.Application.ActivateAction`,
  no parameter) at the object path the Application spec makes from the
  name, `/run/plaa` for `run.plaa`. An app already following the
  bindings does nothing more; one the bus started shows what is bound.
- **`unit:<name>.service`:** `systemctl --user start --no-block` of that
  unit, for an app with no D-Bus activation.
- **Checked, never run through a shell:** a value that is no bus name or
  service name wakes nothing, and the journal says so. A wake that fails,
  as where the app isn't installed or no session bus runs, is said once
  until one works again.
- **During a call:** call streams wake nothing, as a call wakes its app
  through the entity's `call.wake`. On an entity that takes calls, a
  video input waits 2 s after it starts listening, and a video output 2 s
  after its first listener gets ready, before it wakes its app. Either
  wakes nothing if by then the entity's Call input is bound and
  listening, as a call binds its video and Call in either order. A Call
  binding left with no talker doesn't count. The journal says which wake
  it skipped.
- **Who sets it:** `EndpointConfig::set_wake` sets or clears it on every
  input and video output an entity's entry lists, never its pools or
  call streams; an app sets single inputs through `StreamConfig::wake`. The status's `features` lists
  `wake` for a daemon that knows it: an older one reads the file without
  it, and drops it when it writes the file back.

## Calls

An entity can take calls between computers for an app that shows them,
answering for it while the app is closed, and carry a call's sound on
streams of its own (plaa's video calls, stages 1 and 2, John
2026-12-04; foon's since 2026-12-11). Off by default.

```toml
[[endpoint]]
default = true
name = "studio"
call = { name = "Studio desk", wake = "dbus:run.foon" }

[[endpoint.stream]]        # set_call adds these two after the entity's streams
direction = "out"
name = "Call"
channels = 2
audio = "default"          # the default capture device, the microphone
call = true
muted = true               # silence, until the app unmutes it for a call

[[endpoint.stream]]
direction = "in"
name = "Call"
channels = 2
audio = "default"          # the default playback device
call = true
```

- **The messages:** AECP vendor unique, under Scramble Tools' MA-S with
  protocol ID `8C-1F-64-36-C0-09`, as `atdecc::call` encodes them: a u16
  message (bit 15 `u`, always 0), a u16 version (2), a u64 `call_id`,
  then the message's own fields. Probe 1, Ring 2, Ringing 3, Accept 4,
  Decline 5, Busy 6, Cancel 7, Hang up 8, Alive 9, and Preview 10 from
  AV Calling's proposed version 3, with its flags. From version 2 the
  caller's response to Ringing and the callee's Accept carry its streams
  (`CallStreams`): its entity, then its video output and its call sound
  output, each an index and its current format (`0xFFFF` and 0 for
  none), for the other side to bind its own inputs to. A receiver
  ignores fields it doesn't know; a version 1 side sends no streams.
- **What the entity answers:** Probe and Ring, which go to the callee's
  entity, within the 240 ms ATDECC gives a command. The rest of a call
  goes between the two apps' controllers, and gets NOT_IMPLEMENTED here,
  as does everything while `call` is left out.
- **Probe:** SUCCESS with flags (bit 0 takes calls, bit 1 the app is
  open, bit 5 the app supports call preview), then the name: a length
  octet and at most 64 octets of UTF-8. Bit 5 is set only with
  `previews = true` in `call`, which an app that supports preview
  writes; released apps don't.
  Whether the app is open is whether its bus name has an owner on the
  session bus, asked as Probes come and no more than every 2 s, so a
  Probe answers what the bus said last; 0 until it first says.
- **Ring:** SUCCESS at once for a new call, which asks the app owning
  the bus name, started by the bus where it isn't running, for its
  "avb-call" action with one string,
  `<interface>:<controller>:<call_id>:<MAC>:<name>`: the caller's
  controller entity ID and the call's ID in 16 hex digits each, the MAC
  its frames came from in 12, then the caller's name, which may hold `:`.
  The platform data's `avb-ring-flags`, a byte, gives the octet after the
  Ring's name (bit 0 sound alone, bit 1 the caller permits a preview), 0
  where the Ring has none; apps that don't know the key pass over it.
  The journal says each.
- **Limits:** a Ring sent again within 30 s, as when its response was
  lost, gets SUCCESS and wakes nothing more. A new call sooner than 2 s
  after the same caller's last, or 1 s after anyone's, gets NO_RESOURCES,
  as a controller's entity ID is whatever it says. A Ring whose name is
  over 64 octets, not UTF-8 or holds a control character gets
  BAD_ARGUMENTS, as does version 0.
- **Checked:** a `name` over 64 octets or with a control character, or a
  `wake` that is no `dbus:<bus name>`, takes no calls, and the journal
  says so; a unit can't be given the call. busctl gets the call as one
  argument after `--`, never through a shell.
- **The call's sound:** `set_call` gives the entity an output and an
  input named "Call", marked `call = true`, after its streams where it
  has none, and `set_call(None)` takes them away. They are apart from
  Playback and Listen, whose output may feed speakers: two channels at
  48 kHz, the output from the default capture device and the input to
  the default playback device, which the daemon runs itself, rate
  matching included. Both go in class B alone, offering class B's AAF
  formats only (48 kHz in 32 bits, `0x020502200080C000`, by default),
  as a Mac's own AVB takes class A AAF to itself, where no app hears it;
  a call stream that kept a class A format in the file comes back in
  class B. The output takes the microphone as a voice, held short: it
  asks for chunks of 5 ms and keeps 5 ms beyond them, about 10 ms
  sooner than another stream from a device, and a mono microphone
  fills both channels. Neither device is held between calls: the
  talker opens the microphone as its first listener gets ready and
  closes it as the last goes, and the input opens the speaker only while
  it listens. The app binds each side's inputs to the other's outputs
  and plays no sound itself.
- **Mute:** `muted = true` on an output, which
  `EndpointConfig::set_call_muted` sets on the call output, sends silence
  from its next frame on, the stream staying bound and reserved; the
  daemon takes it in place, and the journal says "<entity> <stream>:
  muted" or "unmuted". The talker reads its source all the same, so
  unmuting is at once.
- **No microphone but in a call:** any controller may bind an input to
  the call output, so it is silent unless the app has a call it
  answered (plaa, John 2026-12-06). `set_call` adds it muted, and the
  app unmutes it for an answered call and mutes it as the call ends.
  Should the app die mid-call, the daemon mutes it at once: while the
  entity takes calls it follows the session bus's NameOwnerChanged
  signals, and as the call's `wake` name loses its owner while the
  output is unmuted, it mutes the output in place and writes `muted =
  true` into the file, the journal saying "<entity> Call: muted,
  dbus:<name> lost its owner" (John 2026-12-11, "build the instant mic
  mute too"). Where the signals can't be had, the 2 s looks catch it:
  while the output is unmuted, the daemon asks the session bus every 2 s
  whether the call's `wake` name has an owner, and once two looks in a
  row find none, or
  the first where no answer since the daemon started said it had one,
  it mutes the output in place and writes `muted = true` into the file,
  the journal saying "<entity> Call: muted, dbus:<name> has no owner".
  A check the bus doesn't answer counts the same (John 2026-12-07): one
  that fails, or one still unanswered at the next look, the journal
  then saying "<entity> Call: muted, the session bus didn't answer
  whether dbus:<name> has an owner". A check is ended after 3 s, and no
  new one asked until the last has ended. The daemon never unmutes it.
  The app may unmute it again once it owns its name; where the bus
  still finds no owner, or doesn't answer, the daemon mutes it again
  within about 6 s. The daemon goes by the `wake` name alone, so it is
  to be owned by the app taking that entity's calls and by no other.
- **Sound with pictures:** the call output stamps its frames back toward
  when the microphone captured them, as far as its max transit time
  leaves room (12 ms in class B less 5 ms), and the status says how long
  its samples waited from capture (`capture_lag_ns`) and how much of
  that the stamps take back (`capture_stamped_ns`); the rest plays later
  than its stamps say, which the output's AUDIO_CLUSTER states as its
  path latency once measured (Basic Audio BA-09). The input says how long after its presentation
  times it plays (`playout_ns`), the daemon's own choice about two
  seconds in, and `least_delay` on it in nanoseconds, which
  `EndpointConfig::set_call_least_delay` sets, plays it at least that
  long after them, in place, so an app can hold the sound back to its
  pictures; the journal says "<entity> <stream>: plays at least N ms
  after presentation". A call app using avb-media mutes the Call output
  and takes `least_delay` and the video output's `video_lag_ns` off as
  it starts and as it stops, so one killed mid-call leaves them only
  until it starts again, as the next ring starts it.
- **Who sets it:** `EndpointConfig::set_call(Some((name, wake)))`, or
  `None` to stop. A change of name or wake takes effect in place; adding
  or taking away the call streams changes the entity's model, its other
  streams keeping their places. The status's `features` lists `call`
  for a daemon that knows it, and each stream says `call` and `muted`,
  and `audio_error` while the computer's microphone or speaker fails
  the call (see Status and meters).

## plaa on the daemon

On Linux, plaa is a media app like any other: it has no entity of its
own, and the default entity takes its place and its entity ID.

- **The talker's audio:** the copy of the media window, which plaa now
  pushes into its in-process buffer, plaa plays into the default
  entity's playback device, found by the status's default entity, as a
  second output stream. Other apps can play into the same device, and
  PipeWire mixes them.
- **The input:** plaa records from the default entity's recording
  device into a player window, as `Listened` does now.
- **Status:** plaa reads the status file for the default entity's state,
  gptpd's notes and failures. It shows them where it shows its own now.
- **On and off:** plaa's Network Audio can put this computer on the
  network, starting and enabling the unit, or take it off. Its "Send
  what plays" going off only stops plaa playing into the device, as
  disabling the unit would take triib's entities off the network too.
- plaa's entity name setting (`avb_name`) goes on Linux: the default
  entity is the computer's, renamed by a controller or in the file.

What leaves plaa on Linux, as the in-process entity goes (see
"Decided in review"):

- the entity: own.rs, own/lite.rs, sound.rs and reservation.rs;
- its MRP participants and the sharing client;
- plaa-netraw, which avb-netraw replaces;
- plaa-link@ and the gptpd starting logic.

plaa's controller stays, with its controller ID (0xfc in the instance
octet), for browsing, details and binding listeners to the default
entity, as its Play does now.

On a Mac nothing changes: plaa plays into the Mac's own entity as now.
On Windows there is no entity, as decided.

## triib on the daemon

- host.rs writes the interface's file under the lock, giving its
  entities triib's model, and starts the unit instead of spawning
  triib-endpointd. It reads status and meters at the new paths. triib's
  package installs triib's model file. triib shows the default entity
  with the others, and can't remove it.
- **What goes:**
  - triib's "entities file" setting and move_entities, since the path
    is fixed per interface;
  - triib-endpointd, triib-pipewire, triib-netraw, triib-link@ and
    triib-link-reset@;
  - the spawn: process_group(0), the reaping thread and the log file.
- **What stays:** what triib's window offers for its entities.

## Migration

- **triib's entities:** the first time a person's daemon finds no file
  for an interface, it imports `$XDG_DATA_HOME/triib/entities.toml` for
  that interface. It gives the entities triib's model and pins their
  instances.
- **plaa's entity:** the default entity takes its entity ID, 0x70, so
  controllers' bindings to it carry over; its model ID and stream IDs
  change, and the ESP bench is told first.
- **Device names:** the devices' names change from `triib-` to `avb-`,
  so WirePlumber won't return apps' streams to them the first time. An
  app that played into a triib device picks the new one again once.
- **Old processes:** the daemon binds both claim names while old
  versions can exist (see "One interface, one person"). plaa's entity
  steps aside from MRP on its own MAC as now, so an old plaa and a new
  daemon don't fight.

## The data path

The stream threads stay in the daemon, with no second daemon for them
(avb-streamd is shelved; `streamd.md` says why). Two later steps make
their timing firmer:

- **Locked pages:** the daemon locks (mlock) and touches ahead of time
  only what the stream threads use, their stacks, rings and frame
  buffers, so a page fault never holds one up. That stays under the
  8 MiB a user unit may lock (systemd's DefaultLimitMEMLOCK, 8388608).
  The package sets `vm.compact_unevictable_allowed = 0`, so compaction
  leaves locked pages alone. This waits on the pages being counted.
- **Launch time** (`launch-time.md`), once gptpd's follow-tai keeps the
  PTP hardware clock near CLOCK_TAI: the link units, as root, put mqprio
  and ETF on the interface, and avb-netraw sets SO_TXTIME with
  CLOCK_TAI on a stream's socket before passing it over, as a clock
  other than CLOCK_MONOTONIC takes CAP_NET_ADMIN. Giving avb-netraw
  `cap_net_admin` is the user's decision.

The link units stay as they are.

## Packaging

- **This repository** holds:
  - `crates/avb-endpointd`, the library on crates.io and the daemon
    behind its feature, and `crates/avb-pipewire` (from triib-endpointd
    and triib-pipewire);
  - the `avb-netraw` helper and the `avb-shaper` service;
  - the user unit, the link units and their polkit rule;
  - Arch, Debian and Fedora packages, released as gptpd is.
- **Dependencies:** the package depends on gptpd, rtkit and PipeWire. It
  sets avb-netraw's capability as it installs.
- **What installing says:**
  - a user service runs this computer's AVB entities when an app turns
    one on, and at each desktop login after;
  - a helper may open raw network sockets;
  - starting the link unit changes the interface's transmit settings,
    EEE and PAUSE, and the link reconnects once if EEE or PAUSE were on;
    it changes interrupt moderation only where `/etc/avb-link` asks.
- **plaa and triib** each install their model files and depend on
  avb-endpointd, as plaa's AVB on Linux already needs gptpd.

## Testing

- **Unit:**
  - apps and the daemon changing one file under the lock;
  - the default entity kept through any edit, and made again from its
    default values where removed by hand;
  - instances pinned on import;
  - a missing model;
  - model IDs: the same streams under two models, and an edit to the
    streams, each give a new ID, and a new firmware version doesn't;
  - importing triib's file;
  - stable node names.
- **Link unit:** `packaging/tests/test-link-unit.sh` runs avb-link@'s
  script as systemd would, with ethtool, tc and ip standing in. CI runs
  it on the repository's unit, and each package's test on the one it
  installed.
- **Class shaping:** `scripts/smoke/classes.sh` runs avb-shaper beside two
  daemons in a namespace and checks the rates, that no frames pile up
  beside other traffic, a burst's spacing on the wire, refusals, and that
  nothing stays behind. With `SHAPER=1`, `scripts/smoke/domains.sh`
  checks that it follows a switch's priority and sends nothing stale
  after the link was down.
- **One host:**
  - triib's entities beside the default entity on one daemon;
  - an older plaa's entity at 0x70 holding the default off the network;
  - pw-play or mpv plays into plaa's device, and a listener on a veth
    pair receives it;
  - two interfaces with two instances of the template;
  - the daemon is killed: systemd restarts it, the devices come back,
    and WirePlumber returns the app's stream;
  - PipeWire is restarted: the daemon restarts with it;
  - a refusal (another person's claim) doesn't loop;
  - an SSH-only login doesn't start it;
  - the person logs out: entities depart, with ADP's departing and
    MSRP's leave.
- **Bench, with the ESP session:** esp-synth listens to plaa's entity
  through the daemon while mpv plays into its device, for three hours.
  Compare frames late, starves and gaps with plaa's in-process numbers.
- **Old with new:** an old plaa with the daemon, an old triib-endpointd
  (another person's) beside the daemon, and triib before and after its
  move.

## Network devices as sinks and sources

Adopted (2026-11-10), as the step after step 2, and released in
avb-endpointd 0.3.0:

- the file's modes, pins and hidden streams, and the tool;
- the daemon's controller finding the other devices' streams, and
  the status's list of them;
- a device for each one shown, as wide as its stream takes;
- the default entity's pools, and for destinations, connecting a
  pool talker as an app plays into the device, at the listener's
  current format, releasing it 30 s after, and remembering the
  device as pinned;
- for sources, binding a pool listener to the remote talker as an app
  records from the device, at the talker's current format, the
  stream's channels filling the device's first and silence the rest;
- releasing a device at once when it is no longer shown;
- pool streams with up-to formats, which take a remote stream's
  current format at any count up to 32 channels (below).

Still to do: the bench test with real speakers and microphones.
avb-stream 0.3.5 and later let a shared buffer be wider or narrower
than its stream, so a device wider than its stream's current format
feeds a pool talker its first channels. `scripts/smoke/connect.sh`
tests connecting, with a PipeWire of its own, in a namespace, where no
audio flows for want of gPTP.
Nothing here changes how triib's features work: triib's entities,
devices and controller go on as they are.

The aim is that a media app needs nothing AVB-specific: plaa, mpv or a
DAW plays into a PipeWire device and records from one, as it would
speakers and a microphone. The default entity (step 2) is this
computer on the network, which controllers route. This adds the other
way round: the network's speakers and amp inputs, each a sink of its
own, which connect when an app plays into them, and remote talkers as
sources. PipeWire already works that way for other networks: AirPlay
receivers, Snapcast and ROC appear as local sinks named for the remote
device. Any media app, a DAW among them, reaches a destination or a
source as plaa does, with nothing plaa-specific (the user, 2026-11-10).

It has to serve a home with a few AVB speakers as well as a venue's
Milan network (the user, 2026-11-10). At home there is nothing to set
up: a new speaker shows in every app's output list by itself. Choosing
which devices show is for networks large enough to need it.

### Which devices show

Two modes for each interface, in its file:

- **`destinations = "all"`, the default.** Every compatible listener
  input the daemon finds on another device gets a sink of its own, once
  ADP announces its entity and the daemon has read its model, whether
  the device also talks or not, as an interface or an amp with a
  monitor output does.
  - **This computer's own entities are left out:** the daemon's,
    triib's, and any other advertised from one of this computer's
    network cards, the other daemon's among them where a second card is
    on the same network. A sink into one would play into a local
    listener whose recording device another app may play back, a loop,
    and the desktop's own entities would fill every sound menu. A person
    who wants one pins it.
    - A card is an interface in `/sys/class/net` with a device behind
      it, read again every 10 s. A veth, bridge or tunnel is none: what
      is at a veth's other end or behind a VM's tap is another computer
      on the network, as the smoke tests' two daemons are to each other.
    - Before 0.5.0 only the daemon's own interface counted, so two
      daemons on two cards each listed the other's entities, and with
      both in "all" mode every device on the network showed twice
      (2026-12-08). One of two such daemons in "pinned" mode leaves the
      sinks to the other.
  - An idle sink costs the network nothing: no talker, reservation or
    bandwidth until an app plays into it. Ten speakers are ten PipeWire
    nodes.
  - **Used means remembered.** The first time an app plays into a
    device, the daemon pins it (below). A device never used comes and
    goes with the device; one used keeps its sink while it is off the
    network.
  - **Hidden:** a device on the file's `hide` list gets no sink, such
    as a subwoofer feed or a mixer's aux input. Leaving out a few is
    less work than choosing every one.
- **`destinations = "pinned"`.** Only pinned devices get sinks, for a
  network where every amp and speaker input in every desktop's sound
  menu would make a wrong pick too easy. The status still lists the
  devices found and not pinned, so a front end can say new ones are
  there and offer to pin them.

The daemon never changes the mode itself: switching to pinned as the
list grows would make every sink vanish at once because a speaker was
plugged in. A front end may suggest pinned mode past a dozen or so.

`sources` takes the same two values for remote talkers, as recording
devices, with the same rules, but is `"pinned"` by default. People play
to speakers far more than they record from the network; "all" would
double what every recording picker lists; and a meeting app could take
up a microphone in another room that no one chose. A front end offers
the talkers found, to pin.

### The settings

They sit at the top level of the interface's file, changed under the
lock like any change, by a person, an app, the tool or the daemon:

```toml
# ~/.config/avb-endpointd/enp2s0.toml
destinations = "all"            # or "pinned"
sources = "pinned"              # or "all"

[[hide]]
entity = "0x001b92fffe0123ab"
input = 0
name = "Subwoofer"              # for reading; the ID and index count

[[pin]]
entity = "0x001b92fffe0456cd"
input = 0
name = "Living room"
remembered = true               # pinned by the daemon on first use
```

- Entries are tables rather than `"<id>:<index>"` strings, so each
  carries the device's name beside its ID. `input` is a listener's
  input and `output` a talker's, each the descriptor's index, counted
  from 0 as AEM counts it.
- The daemon writes remembered pins into the file itself, merged by
  entity and index, so a person sees them, and forgets a device by
  removing its entry.
- `name` is only for reading. The daemon fills it in and keeps it
  current; no node name uses it.

### The pools

The default entity carries them after its Playback output 0 and Listen
input 0, with no devices of their own: `destination_talkers` outputs
(4 when left out) and `source_listeners` inputs (4). Their sizes are
settings, not one stream per device, because streams are in the model
ID's hash: a stream added for every device would send every controller
back to read the model each time one comes, goes or is pinned.

### Channels

Every network device has 2, 8, 16 or 32 channels, and no other count
(the user, 2026-11-10). The pool streams carry what a remote stream's
current format holds, up to 32 channels, so a device of an unusual
count, such as a 6-channel amp input, connects as it is set (the user,
2026-11-11).

- **The pools' formats:** each pool stream lists AAF and AM824 formats
  of 2, 8, 16 and 32 channels at each rate the daemon's streams take,
  each an up-to format (IEEE 1722.1-2021, 7.3.3): it admits the same
  format with any count of channels up to its own. At connect the pool
  stream takes the remote stream's current format, adapted from one of
  them, and the remote stream is never set to another. A list is only
  what a stream may take: MSRP reserves the current format alone, at
  connect, so the list costs no bandwidth, and it fits a stream
  descriptor with room to spare. Being fixed, it never changes the
  model ID as devices come and go.
- **Compatible:** a remote input or output is compatible when it
  accepts some count of 32 channels or fewer. One that accepts none,
  such as a MADI input of 64, gets no device in "all" mode, and a pin of
  it says `no-format`; so does one set to more than 32 while it is.
- **A device's width:** each sink or source has the smallest of those
  counts that holds the widest its remote stream accepts, so a DAW
  routes each channel, not a stereo mix: 8 for a 6-channel input, 2 for
  a mono one. It is made once: when a controller changes the remote
  stream's current format, the device stays as it is, and the stream
  carries the channels the current format holds, the rest dropped on a
  sink and silent on a source. The status says how many are live, as
  "2 of 8". The device is made again only when the formats the remote
  stream accepts change, as with new firmware.
- **Ports** are named by position, AUX0 to AUXn, not by the remote
  device's cluster names, so a DAW session that saves its connections
  by port name keeps them through a rename on the device. With
  `node.name` stable as well, a DAW reaches these devices through
  PipeWire's JACK layer as it reaches any other.
- **Latency:** each device keeps the 10 ms margin and the rate
  conversion every device here has. That suits playback and recording;
  monitoring live through one carries it.

### Destination sinks and sources

- **One device for each one shown:** in "all" mode while it is on the
  network, and while it is pinned, whether on the network or not. What
  plays into a pinned device that is off the network is dropped, and
  the status says so, rather than the sink vanishing and WirePlumber
  moving the app to the desktop's speakers without a word.
  - `node.name` is `avb-dest-<entity id>-in-<input>` or
    `avb-src-<entity id>-out-<output>`, from the entity ID and index,
    so WirePlumber's memory of each app's choice survives a rename;
  - one per compatible input or output, not one per device, as a sink
    across several inputs would split channels the pools don't, and an
    amp with several inputs is where a person wants to choose; the
    description is "<device name> <stream name>". A stream with no name
    of its own is numbered from 1 where the device has several that way,
    as a MOTU 8D's four inputs ("8D Input 1" to "8D Input 4"; before
    0.5.0 all four read "8D"), and takes the device's name alone where it
    is the only one, as most home speakers are. Not its localized
    description, as cameras take: a device's strings come after its
    streams, and a PipeWire device keeps the name it was made with, so
    the name would depend on which came first, and a speaker of one
    stream would read "<device name> Audio Stream In" (the 0.5.0 bench
    swap, 2026-12-08);
  - `node.network = true`, and a low session priority, so WirePlumber
    never makes one the default and desktop sounds never reserve on the
    network; the default entity's own devices take the same;
  - at the graph's rate, as every device is, with the stream's side
    converting.
- **Connecting.** When the first app stream links to a destination
  sink, paused or not, the daemon takes a talker from the pool, gives it
  the listener's current format, read over AECP, and sends ACMP's
  connect to the listener as its own controller. The pool talker takes
  the listener's current format at whatever count it holds, through
  its up-to formats, so the reservation is what the listener takes. A
  source works the same way the other round, binding a pool listener
  to the remote talker at its current format, which takes nothing
  from anyone, as talker streams are multicast.
  - **Busy:** a listener bound to another talker, or acquired or locked
    by another controller (CONTROLLER_NOT_AUTHORIZED), is busy. The
    daemon doesn't take it over and doesn't retry in a loop; the status
    says so. Taking a listener over stays a deliberate act in a
    controller, as plaa's Play is now. This holds in "all" mode too,
    so a listener another controller routes is never taken. Another
    talker is any but the default entity's pool talkers, this
    computer's own included: a listener plaa's or triib's talker here
    feeds is busy (fixed in 0.3.1; 0.3.0 counted it free).
  - **Unbound:** a listener the daemon connected that its controller
    then reads unbound, after another controller's disconnect or the
    device's own word, no longer shows as connected. While apps play
    into it the daemon connects it again at once, but only once until
    apps stop playing into it and start again, so it never fights a
    controller that keeps unbinding it (0.3.5; before, the device stayed
    "connected" and silent until apps stopped for 30 s). A listener that
    restarts is read afresh and connected again as it comes back, as
    before.
  - **A changed reservation:** a pool talker takes each listener's
    format, so its reservation changes from one connect to the next.
    It withdraws its Talker Advertise and declares the new one on the
    same stream ID 2 s later, or under the next of its four stream IDs
    when the stream grew, as a bridge polices a stream to the frame
    size it first registered. Some bridges keep the whole old
    reservation for a stream ID while it stays declared: the MOTU
    switch went on reserving a stream that changed from 32 channels in
    class A to 2 in class B as class A for over an hour, so the next
    bridge held the class B frames to its 1 Mbit/s class B floor and
    dropped most of them. With `new_stream_id_on_change` a talker moves
    to its next stream ID whenever its frame size, frames each interval
    or class change, smaller as well as larger. It is on by default from
    0.6.0; 0.3.5 to 0.5.0 had it off unless the file
    said `true`. `new_stream_id_on_change = false` in the file has a
    talker move only when its stream grows.
  - **A new stream in another's place:** a stream's ID follows its
    output's index, so a stream added ahead of others, as the call
    output plaa adds ahead of the pool talkers, gives each one after it
    the index, and the stream ID, another stream had. Declared at once
    under that ID, it met a bridge that still held the old stream's
    value. The PreSonus switch failed the call output, in a pool
    talker's place, and a pool talker, in the video output's, with
    Talker Failed code 16 ("Changes in FirstValue for a registered
    StreamID") for hours, so a call's voice never left this computer
    (2026-12-09). Now a stream new at an index where another went away
    within the last 32 s takes the old one's stream ID if it asks a
    bridge for just what the old one did. Otherwise it takes the next
    of the index's four stream IDs not given up in that time. If every
    other one was given up lately, it waits, as a changed reservation
    does, and takes the old one's once the bridge lets it go. Under
    another stream ID it declares 2 s after the old one was withdrawn.
    It keeps the index's destination address, and a bridge holds the
    old stream ID with that address for a while after its Leave: the
    PreSonus held one 1.2 s and failed a stream declared under the next
    ID meanwhile with code 5 ("Destination address already in use") for
    as long as it stayed declared (2026-12-10). The daemon keeps this
    history only while it runs, so after a restart onto a file whose
    outputs moved it declares them at once, as before.
  - **Releasing:** after the last app stream unlinks, and 30 s more, the
    daemon disconnects, so pauses, seeks and track changes don't cost an
    ACMP and MSRP round each. A device counts as in use while a PipeWire
    link ends at it. Through 0.3.5 it counted while its node ran, which it
    does with no link whenever its driver runs for another app's sound,
    so a destination stayed connected, sending silence, while anything
    else played. It disconnects only a binding it made that
    no one has changed since. A device hidden or unpinned while
    connected is disconnected at once, so its listener doesn't stay
    bound to a pool talker that may go to another device next; and a
    source whose talker leaves the network, as its binding is the
    daemon's own pool listener's.
  - **Stopping:** the daemon disconnects every listener it connected,
    then withdraws its own MSRP declarations, its talkers' and each
    Listener declaration only its own inputs make, and lets them go out
    before the programs sharing the port take its participant over, so
    they carry only theirs. A listener a crash or a power cut left bound
    to one of the default entity's pool talkers, with no connection the
    daemon knows, it disconnects once its controller reads it; a
    binding to another of this computer's talkers, plaa's or triib's,
    is left alone.
  - **Sources** bind a pool listener as the daemon's controller would,
    given to the default entity here, as the socket never brings back
    the daemon's own frames. A pool listener another controller binds
    elsewhere or unbinds is theirs: its device stays unconnected until
    apps stop recording from it and start again, and no source takes a
    pool listener another controller holds bound.
  - **Running out:** a pool stream per connected device, given back with
    the binding. When the pool, the MAAP block (32 talkers) or the
    bridge's bandwidth runs out, the device's status says so.
- **The daemon's controller** has its own entity ID, `FF-FB` in the
  instance octets, beside triib's controller (`FF-FE`), triib-cli's
  (`FF-FD`) and plaa's (`FF-FC`). It advertises no entity, so nothing new
  shows in triib's or Hive's lists, and it acts only on the devices it
  shows, when an app plays into or records from one.
- **Status:** every device found, pinned or not, in one list with the
  same fields, so one list drives a front end's toggles: entity ID,
  input or output index, name, whether it is pinned, remembered or
  hidden, its channels and how many are live, and its state as a plain
  value an app shows as it shows a talker's: `idle`, `connected`,
  `busy`, `offline`, `no-talker`, `no-bandwidth` or `no-format`.

### The tool and the apps

- **A neutral tool:** `avb-endpointd on|off`, `list`, `pin|unpin`,
  `hide|show` and `mode destinations|sources all|pinned`, with
  `--interface`, taking a device's name or entity ID. It starts or
  stops the unit and edits the file under the lock. No app is needed.
  Apps do the same through the library, `config::edit` and `unit`.
- **Other devices' upkeep from the tool:** `avb-endpointd log` and
  `crash` read a device's log and crash dump over the network, as IEEE
  1722.1-2021 memory objects (LOG_OBJECT, CRASH_DUMP) through Address
  Access, so an ESP32 board needs no USB cable to look into. They run as
  a controller of their own and ask a device nothing unless run.
  Released in avb-endpointd 0.3.3. Firmware upload, `firmware` in 0.3.3,
  left for triib-cli in 0.3.4: updating other devices is a controller's
  work, not an endpoint's.
- **plaa's** Network Audio becomes a front end: this computer on or off
  the network, the devices found with hide and pin toggles, new devices
  in pinned mode, the devices' and gptpd's states from the status, and
  its controller for browsing, details and the explicit takeover. plaa
  reaches a destination as any app does, picking its sink as an output
  device, and records from a source the same way; its controller's
  connect is an optional extra. Whether it also goes on playing on the
  computer's own speakers, as "Send what plays" does now, is plaa's own
  feature.
- **triib** is unchanged. It may later offer the same as a front end.
- **Without an AVB app,** a person has the tool or the file. A desktop's
  sound settings can't hide a sink for good, so a small settings panel
  of the daemon's own, or a desktop-neutral way in, may follow later.

### Order and decisions

The daemon's controller, the pools and the network devices are a step
of their own, after step 2. plaa's step, which plays into the default
entity's devices, doesn't wait on it; plaa's front end for the network
devices comes after it.

Settled, with plaa's review (the user, 2026-11-10):

- destinations "all" by default, remembering on first use, with `hide`,
  and "pinned" for large networks;
- this computer's own entities left out of "all";
- one sink per compatible input, not per device;
- devices that also talk shown as well;
- sources "pinned" by default;
- the status listing every device found with the same fields;
- 2, 8, 16 and 32 channels only, each device as wide as the widest of
  those its remote stream accepts, made once, with ports AUX0 to AUXn.

Settled overnight on the user's go-ahead, for the user to revisit
(2026-11-10):

- adopted, as the step after step 2, released as avb-endpointd 0.3.0;
- the 30 s release;
- pools of 4;
- `FF-FB` for the daemon's controller.

In 0.3.0 the status's types are `#[non_exhaustive]`, each with a
`Default`, so later fields are minor releases: apps build them with
`default()` and set fields, and match `Setup`, `Blocked` and
`DeviceState` with a `_` arm. An avb-endpointd before 0.3.0 that
writes the file back drops its pins and hidden streams, which it does
not know.

Later: group sinks, several listeners on one multicast talker playing
the same audio, as AVB does natively; a settings panel.

## Plan

1. **Move without changing behaviour.** In the avb repository, where it
   began:
   - triib-endpointd and triib-pipewire become avb-endpointd (library
     and daemon) and avb-pipewire;
   - avb-netraw, the user unit template and the link units;
   - the step 1 changes above: the lock per interface, the interface
     from `%i`, no invented first entity, both claim names, restart
     statuses, the link retry, and the three link names.

   triib then moves onto it, in triib's session, when the user asks.
2. **The default entity, models, pinned instances, the file lock and
   inotify.** Also devices at a fixed rate, `node.network`, and
   migration.
3. **plaa onto it.** The copy of what plays goes into the device, and
   the input is recorded from its device. The in-process entity and its
   MRP code come out on Linux. plaa's README and PLAN catch up: the
   PLAN's AVB section is already behind the code.
4. **Packages, releases and the bench run.**
5. **Network devices and app rings,** in 0.3.0, on avb-stream 0.4.0.

## Decided in review

- One daemon per interface, as a user unit template. This matches the
  claim, the entity IDs taken from the MAC, gptpd@ and the link units.
- The configuration file stays the apps' interface, with the lock,
  pinned instances and inotify. There is no control socket yet: the
  daemon would still keep a file, and the status file reports outcomes.
  Revisit when an app needs an answer at once.
- An app enables the unit when it adds an entity. A package enabling it
  for every person would run AVB for accounts that never asked.
- The configuration lives in `$XDG_CONFIG_HOME/avb-endpointd/`
  (`~/.config`), not triib's data folder, as a file a person may edit
  or back up (the user, 2026-11-08).
- The link units give the first transmit queue fq_codel, not fq (the
  user, 2026-11-09).
- avb-endpointd, avb-pipewire and avb-netraw live in their own
  repository, Linux-AVB-Endpoint, as gptpd and avb-bridged do, with
  avb's protocol and stream crates from crates.io (the user,
  2026-11-09).
- Entities belong to no app: one default entity on each interface,
  which no app removes, and the others any app adds and removes. The
  default exists whenever the daemon runs, and one removed by hand is
  made again from its default values (the user, 2026-11-09).
- avb-streamd is shelved: the streams' data path stays in avb-endpointd,
  with locked pages and launch time as later steps (the user,
  2026-11-08).
- plaa on Linux runs its entity only through avb-endpointd, and its
  packages depend on it (the user, 2026-11-08). The in-process entity,
  its MRP sharing and step-aside code, and plaa-netraw go.
  - This supersedes the 2026-10-21 ruling's preference for shared code
    that each program runs in its own process.
  - Its point stands: plaa needs a neutral avb package, not triib.
