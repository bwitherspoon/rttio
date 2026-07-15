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
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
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
/// With `--follow`, keeps streaming instead of exiting once the backlog is empty.
#[derive(clap::Args)]
struct DrainArgs {
    #[command(flatten)]
    connect: ConnectArgs,

    /// Keep streaming until interrupted (Ctrl-C) or --timeout elapses
    #[arg(long)]
    follow: bool,

    /// With --follow, stop after this many seconds (a clean exit, not an error)
    #[arg(long)]
    timeout: Option<u64>,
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

fn poll_loop(session: &mut probe_rs::Session, rtt: &mut Rtt, channel_idx: usize) -> Result<()> {
    let stdout = io::stdout();
    let mut out = stdout.lock();
    let mut buf = [0u8; 1024];
    let mut state = KeyState::Normal;

    loop {
        // Drain RTT up channel to stdout
        {
            let mut core = session.core(0)?;
            loop {
                let n = rtt.up_channels()[channel_idx].read(&mut core, &mut buf)?;
                if n == 0 {
                    break;
                }
                out.write_all(&buf[..n])?;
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
                                let mut core = session.core(0)?;
                                rtt.down_channels()[channel_idx].write(&mut core, &bytes)?;
                            }
                        }
                    }
                    KeyState::Prefix => {
                        match key_event.code {
                            KeyCode::Char('q') => break,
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

    Ok(())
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
/// before it can read or write channel data. Returns the live session/RTT handle
/// along with the chip name and a human-readable probe description for logging.
fn connect(args: &ConnectArgs) -> Result<(probe_rs::Session, Rtt, String, String)> {
    let chip = args
        .chip
        .as_deref()
        .context("--chip is required (use --list-probes to see available probes)")?;

    let lister = Lister::new();
    let probes = lister.list_all();

    if probes.is_empty() {
        bail!("No debug probes found");
    }
    if args.probe >= probes.len() {
        bail!(
            "Probe index {} out of range ({} probe(s) found)",
            args.probe,
            probes.len()
        );
    }

    let probe_info = &probes[args.probe];
    let probe_name = probe_info.to_string();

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

    // Halt core briefly to ensure RTT control block is initialised
    {
        let mut core = session.core(0).context("Failed to access core 0")?;
        core.halt(Duration::from_millis(100))
            .context("Failed to halt core")?;
    }

    let region = match args.scan_address {
        Some(addr) => ScanRegion::Exact(addr),
        None => ScanRegion::Ram,
    };

    let rtt = {
        let mut core = session.core(0).context("Failed to access core 0")?;
        Rtt::attach_region(&mut core, &region).context("Failed to attach to RTT")?
    };

    // Resume execution now that we have RTT
    {
        let mut core = session.core(0).context("Failed to access core 0")?;
        core.run().context("Failed to resume core")?;
    }

    Ok((session, rtt, probe_name, chip.to_string()))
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
    let (mut session, mut rtt, _probe_name, _chip) = connect(&args.connect)?;
    validate_up_channel(&mut rtt, channel_idx)?;
    validate_down_channel(&mut rtt, channel_idx)?;

    // Stale boot logs or leftovers from a previous command must not pollute the response.
    drain_backlog(&mut session, &mut rtt, channel_idx)?;

    {
        let mut core = session.core(0).context("Failed to access core 0")?;
        let mut line = args.command.clone().into_bytes();
        line.extend_from_slice(b"\r\n");
        rtt.down_channels()[channel_idx]
            .write(&mut core, &line)
            .context("Failed to write command to RTT down channel")?;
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
/// once the channel goes empty. Used for one-shot (non-`--follow`) drain.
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
    let (mut session, mut rtt, _probe_name, _chip) = connect(&args.connect)?;
    validate_up_channel(&mut rtt, channel_idx)?;

    if !args.follow {
        return pump_to_stdout(&mut session, &mut rtt, channel_idx);
    }

    let interrupted = Arc::new(AtomicBool::new(false));
    {
        let interrupted = interrupted.clone();
        ctrlc::set_handler(move || interrupted.store(true, Ordering::SeqCst))
            .context("Failed to install Ctrl-C handler")?;
    }

    let stdout = io::stdout();
    let mut out = stdout.lock();
    let mut buf = [0u8; 1024];
    let start = Instant::now();
    let timeout = args.timeout.map(Duration::from_secs);

    loop {
        if interrupted.load(Ordering::SeqCst) {
            return Ok(());
        }
        if let Some(timeout) = timeout
            && start.elapsed() >= timeout
        {
            return Ok(());
        }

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
            }
        }

        if any {
            out.flush()?;
        } else {
            std::thread::sleep(Duration::from_millis(5));
        }
    }
}

fn run(connect_args: &ConnectArgs) -> Result<()> {
    if !io::stdin().is_terminal() || !io::stdout().is_terminal() {
        bail!(
            "Interactive mode requires a TTY on stdin and stdout; use `rttio exec` or `rttio drain` for scripts"
        );
    }

    let channel_idx = connect_args.channel;
    let (mut session, mut rtt, probe_name, chip) = connect(connect_args)?;
    validate_up_channel(&mut rtt, channel_idx)?;

    println!("[rttio] Connected — chip: {chip}, probe: {probe_name}, channel: {channel_idx}");

    let _raw = RawMode::enter()?;
    poll_loop(&mut session, &mut rtt, channel_idx)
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

    run(&cli.connect)
}
