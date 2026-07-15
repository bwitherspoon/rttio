use anyhow::{Context, Result, bail};
use clap::Parser;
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
    io::{self, Write},
    path::PathBuf,
    time::Duration,
};

#[derive(Parser)]
#[command(name = "rttio", about = "RTT terminal")]
struct Cli {
    #[command(flatten)]
    connect: ConnectArgs,

    /// List available probes and exit
    #[arg(long)]
    list_probes: bool,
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

fn run(connect_args: &ConnectArgs) -> Result<()> {
    let channel_idx = connect_args.channel;
    let (mut session, mut rtt, probe_name, chip) = connect(connect_args)?;
    validate_up_channel(&mut rtt, channel_idx)?;

    println!("[rttio] Connected — chip: {chip}, probe: {probe_name}, channel: {channel_idx}");

    let _raw = RawMode::enter()?;
    poll_loop(&mut session, &mut rtt, channel_idx)
}

fn main() -> Result<()> {
    let cli = Cli::parse();

    if cli.list_probes {
        return list_probes();
    }

    run(&cli.connect)
}
