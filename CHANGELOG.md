# Changelog

Each avb-endpointd release's changes, newest first. Each section is also
its GitHub release's notes. Releases before 0.4.1 are on the
[releases page](https://github.com/scrambletools/Linux-AVB-Endpoint/releases).

## [0.8.0] (2026-12-22)

Entities now keep to AVB Core's entity model and Basic Video's unit
layout, and a call app can offer call preview. The release takes
atdecc 0.6.0 and avb-stream 0.8.0, whose types are in avb-endpointd's
and avb-pipewire's APIs, so both crates take a minor version.

### AVDECC

- Each controller has its own sequence of unsolicited notifications.
  A registered controller that sends nothing for 30 s is asked whether
  it is there, twice, and dropped if it doesn't answer.
- The entity answers GET_CONFIGURATION, SET_CONFIGURATION,
  START_STREAMING, STOP_STREAMING and GET_DYNAMIC_INFO, which used to
  get NOT_IMPLEMENTED. A controller can stop and start a bound input.
- Every descriptor with a name takes GET_NAME and SET_NAME. Names a
  controller sets come back after a restart: a stream's `label`, the
  entity's `group` and other descriptors' `names`, all kept in the
  file.
- While a controller holds an entity's lock, edits to the file for that
  entity wait until it lets go.
- Controllers are told only of real changes, of locking and unlocking,
  of AS path changes, and of what changed when the daemon rebuilds an
  entity.
- Stream inputs state a buffer length of 2.126 ms where they stated 0,
  and the entity states class A or class B support from its streams'
  formats, where it always stated class A.
- With video on, Playback and Listen move to AUDIO_UNIT 1, and the Call
  and Mic streams stay on AUDIO_UNIT 0 beside VIDEO_UNIT 0 (BV-62).
- The model ID counts a camera's picture sizes and rates, and the model
  revision is 9, so controllers that keep models by ID read them again.

### Video

- MJPEG and H.264 outputs state a path latency of 73.3 ms until their
  app states a lag, where they stated 0 (BV-41). avb-media's own video
  output on a Mac does the same.
- A coded video output declared at more than one frame per interval
  falls back to one when its only listener's reservation fails, until
  its format or picture size changes (BV-60).

### Calls

- `previews = true` in an entity's `call` sets the PREVIEW flag in its
  Probe answers. Only an app that supports call preview writes it, and
  no released app does.
- A ring's flags reach the app as the platform data `avb-ring-flags`, a
  byte, beside the `avb-call` parameter, which is unchanged. Apps that
  don't know the key pass over it.

### Crates

- avb-endpointd: `StreamConfig::label`, `EndpointConfig::group`,
  `EndpointConfig::names` with `DescriptorName`, and
  `CallConfig::previews`. Code that builds these structs field by field
  needs the new fields.
- avb-media: `CallOffer::Offer` takes `previews`, `Ringing` carries the
  ring's flags, and `Extension::previews` lets a Mac's entity state
  PREVIEW.
- avb-media: the Mac's entity reports its reservations and its Call
  streams' counters, and its model goes to revision 8.
- avb-pipewire 0.6.0, on avb-stream 0.8.0.

### Dependencies

- atdecc 0.6.0 and avb-stream 0.8.0 from crates.io, for the AVDECC
  changes and call preview above.

**Full changelog**: https://github.com/scrambletools/Linux-AVB-Endpoint/compare/avb-endpointd-v0.7.4...avb-endpointd-v0.8.0

## [0.7.4] (2026-12-17)

0.7.3 put each H.264 picture's 90 kHz capture time in `h264_timestamp`.
Released apps on avb-stream before 0.7.1, such as foon 0.7.0 and plaa
0.8.0, take that field for the presentation time, so they mistimed
every H.264 picture from a 0.7.3 camera. This release sends what 0.7.2
sent and keeps the rest of 0.7.3.

### Fixes

- A camera's H.264 carries no `h264_timestamp` again, as in 0.7.2. The
  90 kHz capture time (BV-12) comes back once the released apps read
  the AVTP time alone.
- avb-media: an app's H.264 carries its presentation time in
  `h264_timestamp` again, as in 0.7.2.

**Full changelog**: https://github.com/scrambletools/Linux-AVB-Endpoint/compare/avb-endpointd-v0.7.3...avb-endpointd-v0.7.4

## [0.7.3] (2026-12-17)

Fixes from an audit against the Basic Video profile. A camera's coded
pictures now leave by the offset its clusters state, video streams get
class B video's transit time, and a short SET_SAMPLING_RATE can no
longer panic the entity.

### Video

- A camera output's coded pictures go to the MAC by a fixed offset
  after capture: `video_lag_ns`, or one picture's time plus the time
  to code it where that's later. A picture whose last frame would go
  after that is left out whole, and H.264 waits for the next key
  picture (BV-15, BV-40).
- The coding time allowed is the most the output's last run took, or
  40 ms before one has run. The VIDEO_CLUSTERs state the offset, and
  state it again when a new run measures a different time (BV-41).
- A change to `video_lag_ns` starts the camera's capture again, so the
  offset holds while it runs. It used to change in place.
- An app's coded video with `video_lag_ns` set goes by it the same
  way.
- `h264_timestamp` is each picture's 90 kHz capture time, where it was
  its presentation time (BV-12).
- A video output's max transit time defaults to 50 ms (Basic Video §4).
  Class B video had audio's 12 ms, so its pictures are now due 38 ms
  later.

### Fixes

- A SET_SAMPLING_RATE on a VIDEO_CLUSTER with less than its 8 bytes is
  answered BAD_ARGUMENTS. In 0.7.1 and 0.7.2 it panicked.

### Dependencies

- atdecc 0.5.3, with both atdecc fixes above.

**Full changelog**: https://github.com/scrambletools/Linux-AVB-Endpoint/compare/avb-endpointd-v0.7.2...avb-endpointd-v0.7.3

## [0.7.2] (2026-12-16)

A call app can now line up sound and pictures from what each side
states. The video offset and the call sound's capture lag go into the
clusters, and avb-media reads the other side's back.

### Video

- `video_lag_ns` on an app's video output is the time from a picture's
  capture to its going to the MAC. The output's VIDEO_CLUSTERs state it
  as their path latency and change in place with it (BV-41). A camera
  output stated it already.
- A raw output's cluster states its 40 ms capture-to-MAC delay, or
  `video_lag_ns` where that is longer, where it stated 0 (BV-52).
- A call app using avb-media clears `video_lag_ns` as it starts and
  stops, as it does `least_delay`.

### Audio

- The Call output's AUDIO_CLUSTER states, once measured, how long its
  sound waits from capture beyond what its presentation times take
  back (BA-09).

### Crates

- avb-media: `Context::set_video_offset` and `Network::set_video_offset`
  send the video output's pictures that long after capture and have its
  clusters state it, through `video_lag_ns` on Linux and from its own
  entity on a Mac. `set_sent_video_lag` still works but states nothing.
- avb-media: `Context::path_latency` reads the path latency a talker
  output's cluster states for its current format, as
  `Latency::Reading`, `Stated` or `NotStated`, again every five seconds
  while asked.
- avb-endpointd: `config::RAW_VIDEO_DELAY_NS`.

### Dependencies

- atdecc 0.5.2, whose controller sends AEM commands that keep their
  answers out of its model, for reading another entity's video
  clusters.

**Full changelog**: https://github.com/scrambletools/Linux-AVB-Endpoint/compare/avb-endpointd-v0.7.1...avb-endpointd-v0.7.2

## [0.7.1] (2026-12-16)

Video streams now keep to the Basic Video profile, raw video included,
and audio takes the Basic Audio fixes from the avb crates.

### Video

- Inputs take raw video at 240p, 720p and 1080p, and MJPEG at 320x240.
  A raw input shows on its PipeWire camera like any other, or is dumped
  as MJPEG.
- Camera outputs also send raw 240p, converted to BT.709 4:2:2.
- App video outputs offer MJPEG at 720p first, not H.264, and a camera
  offers H.264 only where a probe found it call ready.
- Each video stream is stated in VIDEO_UNIT and VIDEO_CLUSTER
  descriptors. A controller may set the size H.264 goes out at, and the
  talker status gives it in `h264_size`.
- Reservations keep to Basic Video's frames per interval for the link,
  and MJPEG from a camera keeps to 30 pictures a second.
- The AVTP time goes only on the frames Basic Video says carry it.
  JPEGs it doesn't allow (restart markers, other Huffman tables,
  reserved Q) are left out.

### Audio

- AAF talkers send the bits below the bit depth as zero (BA-01).
- GET_SAMPLING_RATE and GET_CLOCK_SOURCE take the standard 4 octets.
- The sample rate can't be changed while another stream is bound or
  streaming at the old one.
- Mappings name only channels the stream's current format carries.

### Crates

- avb-media: `Watching::next` gives a `Watched`, either a coded picture
  or a raw one, so apps that watch video match on it.

### Dependencies

- atdecc 0.5.1 and avb-stream 0.7.1, for raw video (RVF), the video
  clusters and the fixes above.

**Full changelog**: https://github.com/scrambletools/Linux-AVB-Endpoint/compare/avb-endpointd-v0.7.0...avb-endpointd-v0.7.1

## [0.7.0] (2026-12-15)

The daemon is 0.6.0's with two protocol fixes from the avb crates.

### Fixes

- A controller probing an output, or asking for its state, was told the
  stream was on VLAN 0, though the daemon declares it on VLAN 2. Those
  answers and the stream info now give 2 (AVB Core CORE-20).
- An MRPDU holding an invalid event octet (216 or more) was read on past
  it, so a declaration after it, such as a Listener Ready, still
  counted. The MRPDU now ends at that octet and keeps only the values
  before it (AVB Core CORE-11).

### Dependencies

- atdecc 0.5.0, avb-mrp 0.2.0 and avb-stream 0.7.0, for the two fixes
  above.
- avb-endpointd 0.7.0 and avb-pipewire 0.5.0: avb-endpointd's API uses
  atdecc's types and avb-pipewire's uses avb-stream's, so apps that
  build on them move to the new avb crates as well.

**Full changelog**: https://github.com/scrambletools/Linux-AVB-Endpoint/compare/avb-endpointd-v0.6.0...avb-endpointd-v0.7.0

## [0.6.0] (2026-12-12)

The daemon can now send a camera and share a microphone itself, and
apps can make their own entity and see the network. One default
changes: `new_stream_id_on_change` is on.

### Crates

- avb-media 0.7.1 moves here from plaa, where it was plaa-avb: the Milan
  controller, talker, video and call sound that plaa and foon build on.
  It takes the avb crates and avb-endpointd from this workspace.
- avb-pipewire 0.4.1 lists the microphones PipeWire has, for the Mic
  output.

### Video

- Sending a camera: `capture = "/dev/v4l/by-id/..."` on a video output
  has the daemon send that V4L2 camera itself, so a call app needs no
  sender of its own. It offers 1280x720 MJPEG in 4:2:0 first, coded here
  where the camera's own pictures can't go as they are, then the
  camera's H.264. The camera is on while an app in `unmuted_by` holds it,
  and mutes as the last one leaves the session bus. `video_lag_ns` delays
  its pictures for lip sync. The status gains the stream's `capture` and
  `[[local_camera]]`, with each camera's H.264 profile and level, which
  the daemon probes once for each camera an output names and keeps in
  ~/.local/state/avb-endpointd/cameras.toml.
- A video output plaa's Send a camera left offering its formats sends
  plaa's camera instead, muted.
- A video output sending a camera also shows its pictures on this
  computer, as a PipeWire camera named "<entity> <stream> (self)", so a
  call app can show its own picture. It shows the MJPEG pictures the
  output sends while it sends them, and opening it opens no camera. The
  status gives its node as the capture's `self_view`.
- An app can hold a camera off: `held_off_by` mutes it whatever has it
  on, as a call app does while its camera is off in a call. A hold off
  outlasts its app only while the call goes on. Turning "always" off
  leaves each app's hold, and another camera keeps who has it on or off.
- Sharing a microphone: the Mic output sends a microphone, "default" or
  one PipeWire has, while an app turns it on, and can be held off as a
  camera can. It reads the microphone only while it's on and someone
  listens. The status lists the microphones as `[[local_microphone]]`.

### Changes

- Apps make their own entity through the app socket:
  `App::entity(app, name, streams)` makes or finds the entity an app
  owns, with its streams as rings, and keeps it in the file under
  `app = "<app>"`, so lanears installs with no file to edit. An entity
  named as the app asks that no app owns becomes the app's, keeping its
  entity ID. `App::remove_entity` takes it away.
- Apps see the network through the daemon's controller:
  `App::entities()` lists the entities it has read, with their streams'
  formats and bindings, and `App::watch()` tells those that arrive,
  change and depart.
- avb-media binds a listener to a talker already streaming to others in
  the format the talker sends, rather than unbinding the others to set
  the one asked, so a viewer never cuts a call. A call's own bind still
  sets its format, binding the others again after it.
- The Call output mutes the moment the app taking the entity's calls
  leaves the session bus, as the bus's NameOwnerChanged signal says. It
  used to wait for two checks 2 s apart, which could leave the
  microphone open for up to 6 s. The checks stay for when the signal
  can't be had.
- `new_stream_id_on_change` is on by default. A talker whose
  reservation changes, in frame size, frames each interval or class,
  goes on at once under another of its stream IDs. It used to declare
  again on the same one 2 s after withdrawing it, and a bridge that
  kept the old reservation queued the stream by that. A file saying
  `new_stream_id_on_change = false` keeps the old way.

### Fixes

- A call app killed mid-call no longer leaves its sound delay on the
  Call input. avb-media clears it, and mutes the Call output, as the
  app starts as well as when it stops.
- A stream added ahead of others, as the call output plaa adds ahead of
  the pool talkers, gave each stream after it the stream ID another
  stream had moments before. A bridge still holding the old stream's
  reservation, as the PreSonus switch does, refused the new one (Talker
  Failed, code 16) for as long as it stayed declared, so a call's voice
  never reached the other side. Such a stream now goes on under another
  of its place's stream IDs, unless it asks for just what the old one
  did, and declares 2 s after the old one was withdrawn. It keeps its
  place's destination address, which a bridge holds for the old stream
  ID a while after it leaves; the PreSonus failed a new stream ID
  declared meanwhile as using that address (code 5).
- An input listening to a stream on another VLAN than 2 now declares
  that VLAN through MVRP while it listens, so a bridge passes the stream
  on to this computer (AVB Core CORE-21). Streams on VLAN 2, the SR
  classes' own, need nothing more: the daemon declares VLAN 2 anyway.
- A talker carried through a change to the file, under the second or a
  later of its stream IDs, told controllers the first.
- A change to the file had every talker declare at once, even one still
  waiting for a bridge to let its old declaration go, as for 2 s after
  its format changed. It now keeps waiting.
- Writing a binding, mapping or format a controller set put the daemon's
  own copy of every stream back into the file, undoing what an app had
  changed there since the daemon last read it: plaa's unmuting of a
  call's output, or its clearing of the call input's least delay. The
  daemon now writes only what controllers set.
- A call could wake the app an entity's inputs name, such as plaa with
  "Open when a stream is connected" on, twice: through the Call input
  and through the video input the call binds. Call streams now wake
  nothing, as a call wakes its app through `call.wake`. On an entity
  that takes calls, a video input or output waits 2 s before it wakes its
  app, and wakes nothing if the Call input is bound and listening by
  then, whichever the call bound first.
- An edit to the file kept its top-level settings this version doesn't
  know, but dropped an entity's, a call's or a stream's. plaa 0.7.1
  dropped a camera output's `capture` and `unmuted_by` this way. Each of
  them is now written back as it was read, by apps built on this
  version and later.
- On Linux, each open Call or Mic output kept about 80% of a core busy
  under PipeWire: its capture asked for 5 ms chunks, which PipeWire cut
  into periods its cycles never filled whole, so it polled again and
  again. avb-stream 0.6.1 asks for 384 frames at a time, and a call at
  the desk took the daemon under 10% of a core.

### Dependencies

- zune-jpeg 0.5 (MIT, Apache-2.0 or Zlib) decodes a camera's MJPEG where
  the daemon codes it again.

**Full changelog**: https://github.com/scrambletools/Linux-AVB-Endpoint/compare/avb-endpointd-v0.5.0...avb-endpointd-v0.6.0

## [0.5.0] (2026-12-08)

The daemon is 0.4.1's with two fixes to the network devices, and its
crates are on crates.io again.

### Fixes

- A computer with two daemons, one on each of two network cards on the
  same network, listed every device on the network twice, once from
  each daemon, and each daemon listed the other's entities as network
  devices. A daemon now leaves out the entities of every network card
  on the computer, not only its own interface's. With two such daemons,
  set one to `destinations = "pinned"` to leave the sinks to the other.
- A device with several streams that have no names of their own, as a
  MOTU 8D's four inputs, showed each under the device's name alone, so
  they all read "8D". They now read "8D Input 1" to "8D Input 4". A
  device with one such stream keeps its name alone, as before.

### Crates

- avb-endpointd 0.5.0 and avb-pipewire 0.4.0 are on crates.io, with
  everything 0.4.1's packages brought. Since 0.4.0 the library's
  configuration and status structs gained public fields, for video,
  cameras, wake, dumps and calls, so code that builds one field by
  field needs the new ones, hence 0.5.0 rather than 0.4.2.
- avb-pipewire 0.4.0 hands out avb-stream 0.6.0's SharedBuffer, and
  adds the cameras' VirtualCamera.
- The avb crates come from crates.io: atdecc 0.3.1, avb-mrp 0.1.8,
  avb-net 0.1.7 and avb-stream 0.6.0, the same code 0.4.1 was built
  with from git. Building from source no longer fetches from
  github.com.

**Full changelog**: https://github.com/scrambletools/Linux-AVB-Endpoint/compare/avb-endpointd-v0.4.1...avb-endpointd-v0.5.0

## [0.4.1] (2026-12-07)

Everything new is off by default: a daemon with 0.4.0's settings runs
as before.

### Video

- Video inputs (`video = true` on an input): a controller can connect a
  camera, such as Scramble's ESP camera, to this computer. An input
  takes H.264 or progressive MJPEG, reserves its stream on MSRP and
  counts its frames; an app takes the pictures off the port itself.
- PipeWire cameras: an input listening to MJPEG can show as a PipeWire
  camera (`camera = true`). With `cameras = "all"`, or `[[camera]]`
  entries pinning some, each MJPEG video talker on the network is listed
  as a camera whether or not anything streams, and connected only while
  an app shows it.
- Video outputs (`video = true` on an output): an app sends a camera's
  pictures to the network. The daemon describes and reserves the
  stream, in class B, and the status gives the app what it may send.
- Dumps: `dump = "<folder>"` on a video input writes what it takes to a
  clip that keeps each picture's time, H.264 in an .mp4 and MJPEG in an
  .mkv, with a .csv of each picture's arrival. `dump_raw = true` keeps
  the pictures as they came too, and `dump_limit_mb` caps the files.
- Waking an app: `wake = "dbus:<name>"`, or
  `wake = "unit:<name>.service"`, starts an app as an input starts
  listening, or as a video output's first listener gets ready.

### Calls

- `call = { name, wake }` on an entity takes calls between computers for
  the app that shows them, such as plaa. The daemon answers a
  controller's Probe and Ring while the app is closed, and wakes it with
  the call. The messages are AECP vendor unique, under protocol ID
  8C-1F-64-36-C0-09.
- Turning calls on adds a "Call" output and input for the call's sound,
  in class B, from the default microphone and to the default speaker.
  The microphone opens only while the output has a listener, and the
  speaker only while the input listens.
- The Call output starts muted, and the app unmutes it for a call it
  answered. While it is unmuted, the daemon checks every 2 s that the
  call's app is still on the session bus, and mutes the output, in
  place and in the file, once the app is gone or the bus doesn't
  answer.
- Lip sync: the status gives an output's capture lag and an input's
  playout, and `least_delay` on the Call input plays its sound at least
  that long after its presentation times.

### Status

- The status gives the daemon's `version` and the `features` it knows,
  so an app writes a setting only where the daemon reads it.
- A stream's `audio_error` says why its audio device failed it, as a
  device that won't open or a headset unplugged.

### Dependencies

- The avb crates come from scrambletools/avb 8983088 by git, as atdecc
  0.3.1 and avb-stream's changes aren't on crates.io yet. This brings
  avb-mrp 0.1.8, which splits MRPDUs too big for one frame. Building
  from source fetches them from github.com.
- avb-pipewire 0.3.1 adds the cameras' VirtualCamera.
- This release's crates are not on crates.io.

**Full changelog**: https://github.com/scrambletools/Linux-AVB-Endpoint/compare/avb-endpointd-v0.4.0...avb-endpointd-v0.4.1
