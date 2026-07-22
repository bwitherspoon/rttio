# rttio

## Install

```shell
cargo install --git https://github.com/bwitherspoon/rttio.git
```

## Usage

Interactive terminal (requires a TTY on stdin/stdout):

```shell
rttio --chip MCXN947 --scan-address 0x30000410
```

With `--reattach`, interactive mode waits and reattaches to the same probe
if the target or probe drops out, for example across a board power cycle.
Quit during the wait with Ctrl-T q. Without the flag rttio exits on
connection loss. The `exec` and `drain` subcommands never wait or reattach.

Run one command over RTT non-interactively and print its response — for
scripts and agents:

```shell
rttio exec --chip MCXN947 --scan-address 0x30000410 "kernel version"
```

Waits for `--idle-ms` (default 500) of silence on the up channel, or for
`--expect <substring>` to appear if given, then exits 0. Exits non-zero if
`--timeout` (default 10s) elapses first. Any backlog on the up channel is
discarded before the command is sent, so stale boot logs don't pollute the
response.

Dump whatever RTT has already logged, without sending anything:

```shell
rttio drain --chip MCXN947 --scan-address 0x30000410
```
