use anyhow::{Context, Result, bail};
use clap::{Parser, Subcommand};
use crossterm::{
    ExecutableCommand,
    cursor::MoveTo,
    event::{self, Event, KeyCode, KeyEvent, KeyModifiers},
    terminal::{self, Clear, ClearType},
};
use probe_rs::{
    Permissions,
    config::Registry,
    probe::list::Lister,
    rtt::{Rtt, ScanRegion},
};
use std::{
    io::{self, IsTerminal, Write},
    path::PathBuf,
    time::{Duration, Instant},
};

#[derive(Parser)]
#[command(name = "rttio", about = "RTT terminal")]
struct Cli {
    #[command(subcommand)]
    command: Option<Command>,

    #[command(flatten)]
    connect: ConnectArgs,

    /// List available probes and exit
    #[arg(long)]
    list_probes: bool,

    /// Wait and reattach when the target connection is lost
    #[arg(long)]
    reattach: bool,
}

#[derive(Subcommand)]
enum Command {
    /// Send a single shell command over RTT and print its response
    Exec(ExecArgs),
    /// Dump whatever is pending on the up channel and exit
    Drain(DrainArgs),
}

/// `rttio exec`: attach, discard any stale backlog, send one command, and print
/// whatever comes back until the channel goes idle, `--expect` matches, or we
/// time out. Meant for scripts, so it never touches the terminal.
#[derive(clap::Args)]
struct ExecArgs {
    #[command(flatten)]
    connect: ConnectArgs,

    /// Give up and exit non-zero if there's no response within this many seconds
    #[arg(long, default_value_t = 10)]
    timeout: u64,

    /// Consider the response complete after this many ms of silence on the up channel
    #[arg(long, default_value_t = 500)]
    idle_ms: u64,

    /// Consider the response complete as soon as this substring appears
    #[arg(long)]
    expect: Option<String>,

    /// Shell command to send (quote it if it contains spaces)
    command: String,
}

/// `rttio drain`: attach and dump whatever is already sitting on the up channel.
#[derive(clap::Args)]
struct DrainArgs {
    #[command(flatten)]
    connect: ConnectArgs,
}

/// Flags shared by every mode that attaches to a target over RTT.
#[derive(clap::Args)]
struct ConnectArgs {
    /// Target chip name (e.g. MCXN947)
    #[arg(long)]
    chip: Option<String>,

    /// Custom chip description YAML (overrides built-in target)
    #[arg(long)]
    chip_description_path: Option<PathBuf>,

    /// Probe index (default: 0)
    #[arg(long, default_value_t = 0)]
    probe: usize,

    /// RTT channel index (default: 0)
    #[arg(long, default_value_t = 0)]
    channel: usize,

    /// Probe speed in kHz
    #[arg(long)]
    speed: Option<u32>,

    /// Manual RTT control block address (hex, e.g. 0x20000000)
    #[arg(long, value_parser = parse_hex)]
    scan_address: Option<u64>,
}

fn parse_hex(s: &str) -> std::result::Result<u64, String> {
    let s = s
        .strip_prefix("0x")
        .or_else(|| s.strip_prefix("0X"))
        .unwrap_or(s);
    u64::from_str_radix(s, 16).map_err(|e| e.to_string())
}

enum KeyState {
    Normal,
    Prefix,
}

enum PollExit {
    UserQuit,
    TargetLost(anyhow::Error),
}

/// A live debug session with RTT attached, plus the probe identity needed to
/// find the same probe again after a power cycle re-enumerates USB.
struct Connection {
    session: probe_rs::Session,
    rtt: Rtt,
    probe_name: String,
    probe_serial: Option<String>,
    chip: String,
}

struct RawMode;

impl RawMode {
    fn enter() -> Result<Self> {
        terminal::enable_raw_mode().context("Failed to enable raw terminal mode")?;
        Ok(RawMode)
    }
}

impl Drop for RawMode {
    fn drop(&mut self) {
        let _ = terminal::disable_raw_mode();
        print!("\r\n");
    }
}

fn list_probes() -> Result<()> {
    let probes = Lister::new().list_all();
    if probes.is_empty() {
        println!("No debug probes found");
    } else {
        for (i, info) in probes.iter().enumerate() {
            println!("[{}] {}", i, info);
        }
    }
    Ok(())
}

/// Raw mode drops a line without returning the carriage, and a target logging
/// through printk sends a bare newline. Translate those and leave an existing
/// pair alone. `prev` holds the last byte so a pair split across two reads
/// survives.
fn write_translated(out: &mut impl Write, buf: &[u8], prev: &mut u8) -> io::Result<()> {
    let mut start = 0;

    for (i, &byte) in buf.iter().enumerate() {
        let preceding = if i == 0 { *prev } else { buf[i - 1] };

        if byte == b'\n' && preceding != b'\r' {
            out.write_all(&buf[start..i])?;
            out.write_all(b"\r\n")?;
            start = i + 1;
        }
    }

    out.write_all(&buf[start..])?;

    if let Some(&last) = buf.last() {
        *prev = last;
    }

    Ok(())
}

fn poll_loop(
    session: &mut probe_rs::Session,
    rtt: &mut Rtt,
    channel_idx: usize,
) -> Result<PollExit> {
    let stdout = io::stdout();
    let mut out = stdout.lock();
    let mut buf = [0u8; 1024];
    let mut state = KeyState::Normal;
    let mut prev = 0u8;

    loop {
        // Drain RTT up channel to stdout
        {
            let mut core = match session.core(0) {
                Ok(core) => core,
                Err(e) => return Ok(PollExit::TargetLost(e.into())),
            };
            loop {
                let n = match rtt.up_channels()[channel_idx].read(&mut core, &mut buf) {
                    Ok(n) => n,
                    Err(e) => return Ok(PollExit::TargetLost(e.into())),
                };
                if n == 0 {
                    break;
                }
                write_translated(&mut out, &buf[..n], &mut prev)?;
            }
            out.flush()?;
        }

        if event::poll(Duration::from_millis(1))? {
            if let Event::Key(key_event) = event::read()? {
                let ctrl = key_event.modifiers.contains(KeyModifiers::CONTROL);
                match state {
                    KeyState::Normal => {
                        if ctrl && key_event.code == KeyCode::Char('t') {
                            state = KeyState::Prefix;
                        } else {
                            let bytes = key_to_bytes(&key_event);
                            if !bytes.is_empty() && channel_idx < rtt.down_channels().len() {
                                let mut core = match session.core(0) {
                                    Ok(core) => core,
                                    Err(e) => return Ok(PollExit::TargetLost(e.into())),
                                };
                                if let Err(e) =
                                    rtt.down_channels()[channel_idx].write(&mut core, &bytes)
                                {
                                    return Ok(PollExit::TargetLost(e.into()));
                                }
                            }
                        }
                    }
                    KeyState::Prefix => {
                        match key_event.code {
                            KeyCode::Char('q') => return Ok(PollExit::UserQuit),
                            KeyCode::Char('l') => {
                                out.execute(Clear(ClearType::All))?;
                                out.execute(MoveTo(0, 0))?;
                            }
                            _ => {}
                        }
                        state = KeyState::Normal;
                    }
                }
            }
        }
    }
}

fn key_to_bytes(event: &KeyEvent) -> Vec<u8> {
    let ctrl = event.modifiers.contains(KeyModifiers::CONTROL);
    match event.code {
        KeyCode::Char(c) if ctrl => vec![(c as u8) & 0x1f],
        KeyCode::Char(c) => {
            let mut buf = [0u8; 4];
            c.encode_utf8(&mut buf).as_bytes().to_vec()
        }
        KeyCode::Enter => b"\r\n".to_vec(),
        KeyCode::Backspace => b"\x08".to_vec(),
        KeyCode::Tab => b"\t".to_vec(),
        KeyCode::Esc => b"\x1b".to_vec(),
        KeyCode::Up => b"\x1b[A".to_vec(),
        KeyCode::Down => b"\x1b[B".to_vec(),
        KeyCode::Right => b"\x1b[C".to_vec(),
        KeyCode::Left => b"\x1b[D".to_vec(),
        KeyCode::Home => b"\x1b[H".to_vec(),
        KeyCode::End => b"\x1b[F".to_vec(),
        KeyCode::Insert => b"\x1b[2~".to_vec(),
        KeyCode::Delete => b"\x1b[3~".to_vec(),
        KeyCode::PageUp => b"\x1b[5~".to_vec(),
        KeyCode::PageDown => b"\x1b[6~".to_vec(),
        KeyCode::F(1) => b"\x1bOP".to_vec(),
        KeyCode::F(2) => b"\x1bOQ".to_vec(),
        KeyCode::F(3) => b"\x1bOR".to_vec(),
        KeyCode::F(4) => b"\x1bOS".to_vec(),
        KeyCode::F(5) => b"\x1b[15~".to_vec(),
        KeyCode::F(6) => b"\x1b[17~".to_vec(),
        KeyCode::F(7) => b"\x1b[18~".to_vec(),
        KeyCode::F(8) => b"\x1b[19~".to_vec(),
        KeyCode::F(9) => b"\x1b[20~".to_vec(),
        KeyCode::F(10) => b"\x1b[21~".to_vec(),
        KeyCode::F(11) => b"\x1b[23~".to_vec(),
        KeyCode::F(12) => b"\x1b[24~".to_vec(),
        _ => vec![],
    }
}

/// Open the probe, attach to `chip`, and attach RTT — the sequence every mode needs
/// before it can read or write channel data. When `serial` is given the probe is
/// selected by serial number instead of index, so a reattach after USB
/// re-enumeration cannot land on a different probe.
fn connect(args: &ConnectArgs, serial: Option<&str>) -> Result<Connection> {
    let chip = args
        .chip
        .as_deref()
        .context("--chip is required (use --list-probes to see available probes)")?;

    let lister = Lister::new();
    let probes = lister.list_all();

    if probes.is_empty() {
        bail!("No debug probes found");
    }

    let probe_info = match serial {
        Some(sn) => probes
            .iter()
            .find(|info| info.serial_number.as_deref() == Some(sn))
            .with_context(|| format!("No probe with serial {sn} found"))?,
        None => {
            if args.probe >= probes.len() {
                bail!(
                    "Probe index {} out of range ({} probe(s) found)",
                    args.probe,
                    probes.len()
                );
            }
            &probes[args.probe]
        }
    };
    let probe_name = probe_info.to_string();
    let probe_serial = probe_info.serial_number.clone();

    let mut probe = probe_info.open().context("Failed to open probe")?;

    if let Some(khz) = args.speed {
        probe.set_speed(khz).context("Failed to set probe speed")?;
    }

    let mut registry = Registry::from_builtin_families();
    if let Some(path) = &args.chip_description_path {
        let yaml = std::fs::read_to_string(path)
            .with_context(|| format!("Failed to read chip description: {}", path.display()))?;
        registry
            .add_target_family_from_yaml(&yaml)
            .with_context(|| format!("Failed to parse chip description: {}", path.display()))?;
    }

    let mut session = probe
        .attach_with_registry(chip, Permissions::default(), &registry)
        .with_context(|| format!("Failed to attach to {chip}"))?;

    let region = match args.scan_address {
        Some(addr) => ScanRegion::Exact(addr),
        None => ScanRegion::Ram,
    };

    // Scan on the running core. RTT reads are non-intrusive, and the SEGGER
    // control block ID is written last, so a match means the buffer
    // descriptors are already valid. No halt needed.
    let rtt = {
        let mut core = session.core(0).context("Failed to access core 0")?;
        Rtt::attach_region(&mut core, &region).context("Failed to attach to RTT")?
    };

    Ok(Connection {
        session,
        rtt,
        probe_name,
        probe_serial,
        chip: chip.to_string(),
    })
}

/// Retry `connect()` with capped backoff until the target comes back or the
/// user quits with Ctrl-T q. Returns `None` on quit. Only runs after a
/// successful attach, so a bad `--chip` still fails fast at startup. An attach
/// that succeeds before the firmware has registered the requested channel is
/// dropped and retried.
fn reconnect(
    args: &ConnectArgs,
    serial: Option<&str>,
    channel_idx: usize,
) -> Result<Option<Connection>> {
    let mut backoff = Duration::from_millis(250);
    let max_backoff = Duration::from_secs(2);
    let mut state = KeyState::Normal;

    loop {
        if let Ok(mut conn) = connect(args, serial)
            && validate_up_channel(&mut conn.rtt, channel_idx).is_ok()
        {
            return Ok(Some(conn));
        }

        // Back off, but stay responsive to the quit chord while waiting.
        let deadline = Instant::now() + backoff;
        loop {
            let now = Instant::now();
            if now >= deadline {
                break;
            }
            if event::poll(deadline - now)?
                && let Event::Key(key_event) = event::read()?
            {
                let ctrl = key_event.modifiers.contains(KeyModifiers::CONTROL);
                state = match state {
                    KeyState::Normal if ctrl && key_event.code == KeyCode::Char('t') => {
                        KeyState::Prefix
                    }
                    KeyState::Prefix if key_event.code == KeyCode::Char('q') => {
                        return Ok(None);
                    }
                    _ => KeyState::Normal,
                };
            }
        }
        backoff = (backoff * 2).min(max_backoff);
    }
}

fn validate_up_channel(rtt: &mut Rtt, channel_idx: usize) -> Result<()> {
    let up_count = rtt.up_channels().len();
    if channel_idx >= up_count {
        bail!("RTT up channel {channel_idx} not found (target has {up_count} up channel(s))");
    }
    Ok(())
}

fn validate_down_channel(rtt: &mut Rtt, channel_idx: usize) -> Result<()> {
    let down_count = rtt.down_channels().len();
    if channel_idx >= down_count {
        bail!("RTT down channel {channel_idx} not found (target has {down_count} down channel(s))");
    }
    Ok(())
}

/// Read and discard whatever is already sitting in the up channel, without
/// printing it. Used to drop stale boot-log backlog before sending a command.
fn drain_backlog(session: &mut probe_rs::Session, rtt: &mut Rtt, channel_idx: usize) -> Result<()> {
    let mut buf = [0u8; 1024];
    let mut core = session.core(0).context("Failed to access core 0")?;
    loop {
        let n = rtt.up_channels()[channel_idx].read(&mut core, &mut buf)?;
        if n == 0 {
            break;
        }
    }
    Ok(())
}

fn exec_cmd(args: ExecArgs) -> Result<()> {
    let channel_idx = args.connect.channel;
    let Connection {
        mut session,
        mut rtt,
        ..
    } = connect(&args.connect, None)?;
    validate_up_channel(&mut rtt, channel_idx)?;
    validate_down_channel(&mut rtt, channel_idx)?;

    // Stale boot logs or leftovers from a previous command must not pollute the response.
    drain_backlog(&mut session, &mut rtt, channel_idx)?;

    {
        let mut core = session.core(0).context("Failed to access core 0")?;
        let mut line = args.command.clone().into_bytes();
        line.extend_from_slice(b"\r\n");
        // The down buffer is small (16 bytes on a default Zephyr target) and
        // write() returns after a partial write, so push until it all fits.
        let mut written = 0;
        let start = Instant::now();
        while written < line.len() {
            let n = rtt.down_channels()[channel_idx]
                .write(&mut core, &line[written..])
                .context("Failed to write command to RTT down channel")?;
            written += n;
            if written < line.len() {
                if start.elapsed() >= Duration::from_secs(args.timeout) {
                    bail!(
                        "Timed out writing command to RTT down channel ({written} of {} bytes)",
                        line.len()
                    );
                }
                std::thread::sleep(Duration::from_millis(2));
            }
        }
    }

    let stdout = io::stdout();
    let mut out = stdout.lock();
    let mut buf = [0u8; 1024];
    let mut collected = Vec::new();
    let start = Instant::now();
    let mut last_data = Instant::now();
    let timeout = Duration::from_secs(args.timeout);
    let idle = Duration::from_millis(args.idle_ms);

    loop {
        let mut any = false;
        {
            let mut core = session.core(0)?;
            loop {
                let n = rtt.up_channels()[channel_idx].read(&mut core, &mut buf)?;
                if n == 0 {
                    break;
                }
                any = true;
                out.write_all(&buf[..n])?;
                collected.extend_from_slice(&buf[..n]);
            }
        }
        if any {
            out.flush()?;
            last_data = Instant::now();
        }

        if let Some(expect) = &args.expect
            && String::from_utf8_lossy(&collected).contains(expect.as_str())
        {
            return Ok(());
        }

        if last_data.elapsed() >= idle {
            return Ok(());
        }

        if start.elapsed() >= timeout {
            bail!(
                "rttio exec: timed out after {}s waiting for a response to {:?}",
                args.timeout,
                args.command
            );
        }

        if !any {
            std::thread::sleep(Duration::from_millis(5));
        }
    }
}

/// Read whatever is currently pending on the up channel and print it, then return
/// once the channel goes empty.
fn pump_to_stdout(
    session: &mut probe_rs::Session,
    rtt: &mut Rtt,
    channel_idx: usize,
) -> Result<()> {
    let stdout = io::stdout();
    let mut out = stdout.lock();
    let mut buf = [0u8; 1024];
    let mut core = session.core(0).context("Failed to access core 0")?;
    loop {
        let n = rtt.up_channels()[channel_idx].read(&mut core, &mut buf)?;
        if n == 0 {
            break;
        }
        out.write_all(&buf[..n])?;
    }
    out.flush()?;
    Ok(())
}

fn drain_cmd(args: DrainArgs) -> Result<()> {
    let channel_idx = args.connect.channel;
    let Connection {
        mut session,
        mut rtt,
        ..
    } = connect(&args.connect, None)?;
    validate_up_channel(&mut rtt, channel_idx)?;

    pump_to_stdout(&mut session, &mut rtt, channel_idx)
}

fn run(connect_args: &ConnectArgs, reattach: bool) -> Result<()> {
    if !io::stdin().is_terminal() || !io::stdout().is_terminal() {
        bail!(
            "Interactive mode requires a TTY on stdin and stdout; use `rttio exec` or `rttio drain` for scripts"
        );
    }

    let channel_idx = connect_args.channel;
    let mut conn = connect(connect_args, None)?;
    validate_up_channel(&mut conn.rtt, channel_idx)?;

    println!(
        "[rttio] Connected — chip: {}, probe: {}, channel: {}",
        conn.chip, conn.probe_name, channel_idx
    );

    let _raw = RawMode::enter()?;
    loop {
        match poll_loop(&mut conn.session, &mut conn.rtt, channel_idx)? {
            PollExit::UserQuit => return Ok(()),
            PollExit::TargetLost(err) => {
                if !reattach {
                    return Err(err);
                }
                print!("\r\n[rttio] Target lost: {err}\r\n");
                io::stdout().flush()?;
                let serial = conn.probe_serial.clone();
                // Release the old USB handle before reopening the probe. A
                // re-enumerated probe will not open while a stale handle lives.
                drop(conn);
                conn = match reconnect(connect_args, serial.as_deref(), channel_idx)? {
                    Some(conn) => conn,
                    None => return Ok(()),
                };
                print!("[rttio] Reattached\r\n");
                io::stdout().flush()?;
            }
        }
    }
}

fn main() -> Result<()> {
    let cli = Cli::parse();

    if let Some(command) = cli.command {
        return match command {
            Command::Exec(args) => exec_cmd(args),
            Command::Drain(args) => drain_cmd(args),
        };
    }

    if cli.list_probes {
        return list_probes();
    }

    run(&cli.connect, cli.reattach)
}
