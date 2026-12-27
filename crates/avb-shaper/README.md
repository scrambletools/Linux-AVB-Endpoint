# avb-shaper

The service behind `avb-shaper@<interface>`, for
[avb-endpointd](https://crates.io/crates/avb-endpointd) on Linux. It
shapes the frames of SR class A and class B on an interface, each class
at the bandwidth its streams reserve, with a credit-based shaper (AVB
Core 3.4) made from the kernel's `sch_htb`. Only root may change an
interface's queues, so the daemon, an ordinary program, asks this
service.

It is off until someone enables it:

    sudo systemctl enable --now avb-shaper@enp5s0

`docs/endpointd.md` says what it does to the interface and what it
refuses. Stopping it puts the interface's queue back as avb-link@ sets
it.

## Protocol

A program connects to `/run/avb-shaper/<interface>/socket` and sends one
line for all it reserves:

    <class A> <class B>

Each class is `priority:octets:frames`: its priority on the network, and
the octets, with everything a frame takes on the wire, and frames it
reserves each second, both 0 for none. The service answers each line with
`ok` or `refused <why>`. The last program to send a line is the one it
follows, and as that one disconnects both classes go unshaped.

## License

MIT OR Apache-2.0, at your option.
