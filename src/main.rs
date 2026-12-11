#![cfg_attr(not(windows), allow(dead_code))]

use chrono::{Datelike, NaiveDate, NaiveDateTime, Timelike};
use serialport::{ClearBuffer, DataBits, FlowControl, Parity, SerialPort, SerialPortType, StopBits};
use std::{
    env,
    fs::{self, OpenOptions},
    io::{Read, Write},
    net::{Ipv4Addr, UdpSocket},
    path::{Path, PathBuf},
    sync::{Arc, Mutex, atomic::{AtomicBool, AtomicU64, AtomicU8, Ordering}},
    thread,
    time::{Duration, Instant},
};

const SERVICE_NAME: &str = "GPSNTP";
const DEFAULT_CONFIG: &str = r#"; GPSNTP configuration
; GPS-only NTP server. The Windows system clock is never used as a fallback.

[serial]
port=COM3
baud=9600

[ntp]
bind=0.0.0.0
port=11123
max_age_seconds=3

[logging]
level=info
file=gpsntp.log
"#;

/// How long a single serial read may block (also bounds the reaction time to a stop request).
const SERIAL_READ_TIMEOUT: Duration = Duration::from_millis(500);
/// Warn when the port is open but silent for this long.
const NO_DATA_WARN_AFTER: Duration = Duration::from_secs(5);
/// Close and re-open the port when it has been silent for this long.
const NO_DATA_RECONNECT_AFTER: Duration = Duration::from_secs(30);
/// Warn when bytes arrive but none of them form a valid NMEA sentence for this long.
const NO_NMEA_WARN_AFTER: Duration = Duration::from_secs(10);
/// Minimum interval between repeats of the same warning.
const WARN_REPEAT: Duration = Duration::from_secs(10);
/// Interval of the periodic status line in --console mode.
const STATUS_INTERVAL: Duration = Duration::from_secs(10);
/// NMEA sentences are at most 82 characters; anything far beyond that is garbage.
const MAX_LINE_LEN: usize = 512;
/// Largest accepted step between two consecutive RMC timestamps.
const MAX_RMC_STEP_MS: i64 = 10_000;
/// GPS week-number rollover bugs in receiver firmware report dates ~19.7 years in the past.
const MIN_PLAUSIBLE_YEAR: i32 = 2020;

static CONSOLE: AtomicBool = AtomicBool::new(false);
static VERBOSE: AtomicBool = AtomicBool::new(false);
/// 0 = error, 1 = warn, 2 = info, 3 = debug (applies to the log file; --console always prints everything).
static LOG_LEVEL: AtomicU8 = AtomicU8::new(2);

#[derive(Clone)]
struct Config {
    com_port: String,
    baud: u32,
    bind: String,
    ntp_port: u16,
    max_age: Duration,
    log_file: PathBuf,
    level: u8,
}

#[derive(Clone)]
struct GpsClock {
    utc_at_sample: NaiveDateTime,
    sampled_at: Instant,
}

/// State shared between the GPS reader thread and the NTP server thread.
#[derive(Default)]
struct Shared {
    clock: Mutex<Option<GpsClock>>,
    ntp_served: AtomicU64,
    ntp_ignored: AtomicU64,
}

fn set_clock(shared: &Shared, value: Option<GpsClock>) {
    if let Ok(mut g) = shared.clock.lock() { *g = value; }
}

/// GPS time extrapolated to the instant `at` using the monotonic clock.
fn gps_time_at(gps: &GpsClock, at: Instant) -> Option<NaiveDateTime> {
    let elapsed = chrono::Duration::from_std(at.saturating_duration_since(gps.sampled_at)).ok()?;
    gps.utc_at_sample.checked_add_signed(elapsed)
}

// ---------------------------------------------------------------------------------------------
// Logging
// ---------------------------------------------------------------------------------------------

fn level_rank(level: &str) -> u8 {
    match level {
        "ERROR" => 0,
        "WARN" => 1,
        "INFO" => 2,
        _ => 3,
    }
}

/// Writes to the log file (subject to `logging.level`) and mirrors everything to the terminal in --console mode.
fn log_line(path: &Path, level: &str, message: &str) {
    let now = chrono::Local::now();
    if CONSOLE.load(Ordering::Relaxed) {
        println!("{} [{:<5}] {}", now.format("%H:%M:%S"), level, message);
    }
    if level_rank(level) > LOG_LEVEL.load(Ordering::Relaxed) { return; }
    if let Some(parent) = path.parent() { let _ = fs::create_dir_all(parent); }
    if let Ok(mut f) = OpenOptions::new().create(true).append(true).open(path) {
        let _ = writeln!(f, "{} [{}] {}", now.format("%Y-%m-%d %H:%M:%S"), level, message);
    }
}

/// Terminal-only output (periodic status, raw NMEA); never written to the log file.
fn console_line(message: &str) {
    if CONSOLE.load(Ordering::Relaxed) {
        println!("{} {}", chrono::Local::now().format("%H:%M:%S"), message);
    }
}

/// Returns true (and records `now`) when at least `every` has passed since the last time it returned true.
fn due(last: &mut Option<Instant>, now: Instant, every: Duration) -> bool {
    match last {
        Some(t) if now.duration_since(*t) < every => false,
        _ => { *last = Some(now); true }
    }
}

/// Sleeps in small steps; returns false when a stop was requested.
fn sleep_interruptible(stop: &AtomicBool, total: Duration) -> bool {
    let step = Duration::from_millis(100);
    let mut waited = Duration::ZERO;
    while waited < total {
        if stop.load(Ordering::Relaxed) { return false; }
        thread::sleep(step);
        waited += step;
    }
    !stop.load(Ordering::Relaxed)
}

// ---------------------------------------------------------------------------------------------
// Configuration
// ---------------------------------------------------------------------------------------------

/// Reads a text file, tolerating a UTF-8 BOM and UTF-16 (both are produced by common Windows editors/shells).
fn read_text_file(path: &Path) -> Result<String, String> {
    let bytes = fs::read(path).map_err(|e| format!("Cannot read {}: {e}", path.display()))?;
    if bytes.starts_with(&[0xFF, 0xFE]) {
        let units: Vec<u16> = bytes[2..].chunks_exact(2).map(|c| u16::from_le_bytes([c[0], c[1]])).collect();
        return Ok(String::from_utf16_lossy(&units));
    }
    if bytes.starts_with(&[0xFE, 0xFF]) {
        let units: Vec<u16> = bytes[2..].chunks_exact(2).map(|c| u16::from_be_bytes([c[0], c[1]])).collect();
        return Ok(String::from_utf16_lossy(&units));
    }
    let text = String::from_utf8_lossy(&bytes).into_owned();
    Ok(text.trim_start_matches('\u{feff}').to_string())
}

fn parse_ini(path: &Path) -> Result<Config, String> {
    if !path.exists() {
        if let Some(parent) = path.parent() { fs::create_dir_all(parent).map_err(|e| e.to_string())?; }
        fs::write(path, DEFAULT_CONFIG).map_err(|e| e.to_string())?;
    }
    let contents = read_text_file(path)?;
    let mut section = String::new();
    let mut values = std::collections::HashMap::<String, String>::new();
    for raw in contents.lines() {
        let line = raw.trim();
        if line.is_empty() || line.starts_with(';') || line.starts_with('#') { continue; }
        if line.starts_with('[') && line.ends_with(']') { section = line[1..line.len()-1].trim().to_ascii_lowercase(); continue; }
        if let Some((k, v)) = line.split_once('=') { values.insert(format!("{}.{}", section, k.trim().to_ascii_lowercase()), v.trim().to_string()); }
    }
    let get = |key: &str| values.get(key).map(String::as_str);
    let com_port = get("serial.port").unwrap_or("COM3").trim().trim_start_matches(r"\\.\").to_string();
    if com_port.is_empty() { return Err("serial.port must not be empty".into()); }
    let baud: u32 = get("serial.baud").unwrap_or("9600").parse().map_err(|_| "serial.baud must be an integer".to_string())?;
    if baud == 0 { return Err("serial.baud cannot be 0".into()); }
    let bind = get("ntp.bind").unwrap_or("0.0.0.0").to_string();
    if bind.parse::<Ipv4Addr>().is_err() { return Err(format!("ntp.bind must be an IPv4 address such as 0.0.0.0 (got '{bind}')")); }
    let ntp_port: u16 = get("ntp.port").unwrap_or("11123").parse().map_err(|_| "ntp.port must be between 1 and 65535".to_string())?;
    if ntp_port == 0 { return Err("ntp.port cannot be 0".into()); }
    let max_age: u64 = get("ntp.max_age_seconds").unwrap_or("3").parse().map_err(|_| "ntp.max_age_seconds must be an integer".to_string())?;
    if !(1..=30).contains(&max_age) { return Err("ntp.max_age_seconds must be 1..30".into()); }
    let level = match get("logging.level").unwrap_or("info").to_ascii_lowercase().as_str() {
        "error" => 0,
        "warn" | "warning" => 1,
        "info" => 2,
        "debug" | "trace" => 3,
        other => return Err(format!("logging.level must be error, warn, info or debug (got '{other}')")),
    };
    Ok(Config {
        com_port, baud, bind, ntp_port,
        max_age: Duration::from_secs(max_age),
        log_file: PathBuf::from(get("logging.file").unwrap_or("gpsntp.log")),
        level,
    })
}

// ---------------------------------------------------------------------------------------------
// NMEA parsing
// ---------------------------------------------------------------------------------------------

fn nmea_checksum_ok(line: &str) -> bool {
    let s = line.trim();
    let Some(body) = s.strip_prefix('$') else { return false; };
    let Some((payload, checksum)) = body.split_once('*') else { return false; };
    // `get` (not slicing) so that multi-byte characters after '*' cannot cause a panic.
    let Some(hex) = checksum.get(..2) else { return false; };
    let expected = match u8::from_str_radix(hex, 16) { Ok(v) => v, Err(_) => return false };
    payload.bytes().fold(0u8, |acc, b| acc ^ b) == expected
}

/// True for an RMC sentence that says "no valid data": status V, or mode indicator N (NMEA 2.3+).
fn is_void_rmc(line: &str) -> bool {
    if !nmea_checksum_ok(line) { return false; }
    let Some(body) = line.trim().strip_prefix('$').and_then(|s| s.split('*').next()) else { return false; };
    let fields: Vec<&str> = body.split(',').collect();
    fields.len() >= 3 && fields[0].ends_with("RMC") && (fields[2] == "V" || fields.get(12).is_some_and(|mode| *mode == "N"))
}

fn parse_rmc(line: &str) -> Option<NaiveDateTime> {
    if !nmea_checksum_ok(line) { return None; }
    let body = line.trim().strip_prefix('$')?.split('*').next()?;
    let fields: Vec<&str> = body.split(',').collect();
    if fields.len() < 10 || !fields[0].ends_with("RMC") || fields[2] != "A" { return None; }
    // NMEA 2.3+ mode indicator N means data is not valid.
    if fields.get(12).is_some_and(|mode| *mode == "N") { return None; }
    let t = fields[1];
    let d = fields[9];
    if !t.is_ascii() || !d.is_ascii() { return None; }
    if t.len() < 6 || d.len() != 6 { return None; }
    let hour: u32 = t[0..2].parse().ok()?;
    let minute: u32 = t[2..4].parse().ok()?;
    let second: u32 = t[4..6].parse().ok()?;
    let nanos = if let Some(frac) = t.split_once('.').map(|x| x.1) {
        let digits: String = frac.chars().take(9).collect();
        format!("{digits:0<9}").parse::<u32>().ok()?
    } else { 0 };
    let day: u32 = d[0..2].parse().ok()?;
    let month: u32 = d[2..4].parse().ok()?;
    let yy: i32 = d[4..6].parse().ok()?;
    // NMEA two-digit year convention: 80..99 => 1980..1999; 00..79 => 2000..2079.
    let year = if yy >= 80 { 1900 + yy } else { 2000 + yy };
    NaiveDate::from_ymd_opt(year, month, day)?.and_hms_nano_opt(hour, minute, second, nanos)
}

/// Number of satellites used (field 7) from a checksum-verified GGA sentence; diagnostic only.
fn gga_satellites_used(line: &str) -> Option<u32> {
    let body = line.get(1..)?.split('*').next()?;
    let mut fields = body.split(',');
    if !fields.next()?.ends_with("GGA") { return None; }
    fields.nth(6)?.parse().ok()
}

fn sentence_id(line: &str) -> &str {
    line.get(1..).and_then(|s| s.split([',', '*']).next()).unwrap_or("?")
}

// ---------------------------------------------------------------------------------------------
// Serial port handling
// ---------------------------------------------------------------------------------------------

fn port_kind(t: &SerialPortType) -> String {
    match t {
        SerialPortType::UsbPort(info) => {
            let name = info.product.clone().or_else(|| info.manufacturer.clone()).unwrap_or_else(|| "USB serial".to_string());
            format!("{name}, USB {:04x}:{:04x}", info.vid, info.pid)
        }
        SerialPortType::PciPort => "PCI".to_string(),
        SerialPortType::BluetoothPort => "Bluetooth".to_string(),
        _ => "unknown".to_string(),
    }
}

/// Returns (configured port is among the detected ports, human-readable list of detected ports).
fn available_ports_summary(configured: &str) -> (bool, String) {
    match serialport::available_ports() {
        Ok(ports) if ports.is_empty() => (false, "none".to_string()),
        Ok(ports) => {
            let present = ports.iter().any(|p| p.port_name.eq_ignore_ascii_case(configured));
            let list = ports.iter().map(|p| format!("{} [{}]", p.port_name, port_kind(&p.port_type))).collect::<Vec<_>>().join(", ");
            (present, list)
        }
        // Cannot tell; do not claim the port is missing.
        Err(e) => (true, format!("could not enumerate ports: {e}")),
    }
}

fn print_ports() {
    match serialport::available_ports() {
        Ok(ports) if ports.is_empty() => println!("No serial ports detected."),
        Ok(ports) => {
            println!("Detected serial ports:");
            for p in ports { println!("  {:<8} {}", p.port_name, port_kind(&p.port_type)); }
        }
        Err(e) => eprintln!("GPSNTP: cannot enumerate serial ports: {e}"),
    }
}

fn open_error_hint(e: &serialport::Error) -> &'static str {
    use serialport::ErrorKind;
    match &e.kind {
        ErrorKind::Io(std::io::ErrorKind::PermissionDenied) =>
            " - access denied: the port is probably in use by another program (PuTTY, another GPSNTP instance, or the GPSNTP service; use --stop first)",
        ErrorKind::Io(std::io::ErrorKind::NotFound) | ErrorKind::NoDevice =>
            " - the port does not exist (wrong COM number, or the receiver is unplugged)",
        _ => "",
    }
}

fn open_port(cfg: &Config) -> serialport::Result<Box<dyn SerialPort>> {
    serialport::new(&cfg.com_port, cfg.baud)
        .data_bits(DataBits::Eight)
        .parity(Parity::None)
        .stop_bits(StopBits::One)
        .flow_control(FlowControl::None)
        .timeout(SERIAL_READ_TIMEOUT)
        .open()
}

#[derive(Default)]
struct SessionStats {
    bytes: u64,
    lines: u64,
    bad_checksum: u64,
    overflows: u64,
    rmc_active: u64,
    rmc_void: u64,
}

enum SessionEnd {
    Stopped,
    Lost(String),
}

/// Per-connection NMEA/fix state machine. Publishes GPS time to `Shared` and reports every state change.
struct Session<'a> {
    cfg: &'a Config,
    shared: &'a Shared,
    stats: SessionStats,
    last_utc: Option<NaiveDateTime>,
    last_accept: Option<Instant>,
    last_valid_nmea: Option<Instant>,
    saw_valid_nmea: bool,
    serving: bool,
    ever_served: bool,
    no_fix_reported: bool,
    date_warned: bool,
    /// Satellites used in the position solution, from the latest GGA sentence.
    sats_used: Option<u32>,
}

impl<'a> Session<'a> {
    fn new(cfg: &'a Config, shared: &'a Shared) -> Self {
        Session {
            cfg, shared,
            stats: SessionStats::default(),
            last_utc: None, last_accept: None, last_valid_nmea: None,
            saw_valid_nmea: false, serving: false, ever_served: false,
            no_fix_reported: false, date_warned: false, sats_used: None,
        }
    }

    fn log(&self, level: &str, message: &str) { log_line(&self.cfg.log_file, level, message); }

    fn on_line(&mut self, raw: &[u8]) {
        let text = String::from_utf8_lossy(raw);
        let line = text.trim();
        if line.is_empty() { return; }
        self.stats.lines += 1;
        if VERBOSE.load(Ordering::Relaxed) { console_line(&format!("NMEA <- {line}")); }
        if !line.starts_with('$') { return; }
        if !nmea_checksum_ok(line) { self.stats.bad_checksum += 1; return; }
        let now = Instant::now();
        self.last_valid_nmea = Some(now);
        if !self.saw_valid_nmea {
            self.saw_valid_nmea = true;
            self.log("INFO", &format!("Receiving valid NMEA data from the GPS receiver (first sentence: {})", sentence_id(line)));
        }
        if let Some(n) = gga_satellites_used(line) { self.sats_used = Some(n); }
        if is_void_rmc(line) {
            self.on_void();
        } else if let Some(utc) = parse_rmc(line) {
            self.on_active(utc, now);
        }
    }

    fn on_void(&mut self) {
        self.stats.rmc_void += 1;
        set_clock(self.shared, None);
        self.last_utc = None;
        if self.serving {
            self.serving = false;
            self.no_fix_reported = true;
            self.log("WARN", "GPS fix lost (RMC reports no valid data): NTP responses are suspended");
        } else if !self.no_fix_reported {
            self.no_fix_reported = true;
            self.log("INFO", "GPS receiver reports no fix yet (RMC status V): waiting for a fix, not serving NTP");
        }
    }

    fn on_active(&mut self, utc: NaiveDateTime, now: Instant) {
        self.stats.rmc_active += 1;
        let stamp = utc.format("%Y-%m-%d %H:%M:%S").to_string();
        if utc.year() < MIN_PLAUSIBLE_YEAR {
            set_clock(self.shared, None);
            self.last_utc = None;
            self.serving = false;
            if !self.date_warned {
                self.date_warned = true;
                self.log("WARN", &format!("GPS reports an implausible date ({stamp} UTC, before {MIN_PLAUSIBLE_YEAR}): possible GPS week-number rollover in the receiver firmware. Not serving NTP"));
            }
            return;
        }
        self.date_warned = false;
        self.no_fix_reported = false;
        match self.last_utc {
            Some(previous) => {
                let delta = utc.signed_duration_since(previous).num_milliseconds();
                if (0..=MAX_RMC_STEP_MS).contains(&delta) {
                    set_clock(self.shared, Some(GpsClock { utc_at_sample: utc, sampled_at: now }));
                    self.last_accept = Some(now);
                    if !self.serving {
                        self.serving = true;
                        if self.ever_served {
                            self.log("INFO", &format!("GPS time is valid again ({stamp} UTC): NTP responses resumed"));
                        } else {
                            self.log("INFO", &format!("GPS time validated ({stamp} UTC): NTP server is now serving GPS time"));
                        }
                        self.ever_served = true;
                    }
                    if VERBOSE.load(Ordering::Relaxed) { console_line(&format!("GPS time accepted: {stamp} UTC")); }
                } else {
                    set_clock(self.shared, None);
                    if self.serving {
                        self.serving = false;
                        self.log("WARN", &format!("GPS time jump of {delta} ms detected: NTP responses suspended, re-priming from consecutive RMC sentences"));
                    } else {
                        self.log("WARN", &format!("GPS time jump of {delta} ms detected: re-priming from consecutive RMC sentences"));
                    }
                }
            }
            None => {
                set_clock(self.shared, None);
                self.serving = false;
                self.log("INFO", &format!("GPS fix acquired (first active RMC: {stamp} UTC): waiting for the next consistent sample"));
            }
        }
        self.last_utc = Some(utc);
    }

    /// Called after every read (including timeouts): detects stale GPS time.
    fn tick(&mut self, now: Instant) {
        if self.serving {
            if let Some(t) = self.last_accept {
                let age = now.duration_since(t);
                if age > self.cfg.max_age {
                    self.serving = false;
                    self.log("WARN", &format!(
                        "GPS time is stale (no valid RMC for {:.1} s, limit {} s): NTP responses are suspended",
                        age.as_secs_f32(), self.cfg.max_age.as_secs()));
                }
            }
        }
    }

    /// Compact one-line status (fits an 80-column console together with the time prefix), e.g.
    /// `COM3 | RMC 0A/124V | fix none | sats 0 | NTP off | req 0/0` (fix: none, wait = priming, ok = serving)
    fn status_line(&self) -> String {
        let fix = if self.serving { "ok" } else if self.last_utc.is_some() { "wait" } else { "none" };
        let mut s = format!("{} | RMC {}A/{}V | fix {}", self.cfg.com_port, self.stats.rmc_active, self.stats.rmc_void, fix);
        if let Some(n) = self.sats_used { s.push_str(&format!(" | sats {n}")); }
        s.push_str(&format!(
            " | NTP {} | req {}/{}",
            if self.serving { "on" } else { "off" },
            self.shared.ntp_served.load(Ordering::Relaxed), self.shared.ntp_ignored.load(Ordering::Relaxed)));
        if self.stats.bad_checksum > 0 { s.push_str(&format!(" | bad {}", self.stats.bad_checksum)); }
        if self.serving {
            let gps = self.shared.clock.lock().ok().and_then(|g| g.clone());
            if let Some(t) = gps.and_then(|g| gps_time_at(&g, Instant::now())) {
                s.push_str(&format!(" | {}Z", t.format("%H:%M:%S")));
            }
        }
        s
    }
}

/// Reads NMEA from an open port until it is lost, goes silent, or a stop is requested.
fn read_session(cfg: &Config, shared: &Shared, stop: &AtomicBool, mut port: Box<dyn SerialPort>, reconnect: bool) -> SessionEnd {
    // Many USB-serial adapters and GPS dongles only transmit while DTR/RTS are asserted (terminal programs do this on open).
    let dtr = port.write_data_terminal_ready(true);
    let rts = port.write_request_to_send(true);
    let _ = port.clear(ClearBuffer::Input);
    let line_state = format!(
        "DTR {}, RTS {}",
        if dtr.is_ok() { "asserted" } else { "not supported" },
        if rts.is_ok() { "asserted" } else { "not supported" });
    log_line(&cfg.log_file, "INFO", &format!(
        "GPS serial port {} {} at {} baud (8N1, no flow control, {})",
        cfg.com_port, if reconnect { "re-opened" } else { "opened" }, cfg.baud, line_state));

    let mut session = Session::new(cfg, shared);
    let started = Instant::now();
    let mut last_data = started;
    let mut last_status = started;
    let mut last_nodata_warn: Option<Instant> = None;
    let mut last_nonmea_warn: Option<Instant> = None;
    let mut chunk = [0u8; 256];
    let mut line: Vec<u8> = Vec::with_capacity(MAX_LINE_LEN);
    let mut skipping = false;

    let reason = loop {
        if stop.load(Ordering::Relaxed) { return SessionEnd::Stopped; }
        match port.read(&mut chunk) {
            Ok(0) => {}
            Ok(n) => {
                last_data = Instant::now();
                session.stats.bytes += n as u64;
                for &b in &chunk[..n] {
                    match b {
                        b'\n' => {
                            if skipping { skipping = false; } else { session.on_line(&line); }
                            line.clear();
                        }
                        b'\r' => {}
                        _ if skipping => {}
                        _ => {
                            if line.len() < MAX_LINE_LEN { line.push(b); }
                            else { line.clear(); skipping = true; session.stats.overflows += 1; }
                        }
                    }
                }
            }
            // A timeout in the middle of a sentence is normal: `line` keeps the partial data.
            Err(e) if matches!(e.kind(), std::io::ErrorKind::TimedOut | std::io::ErrorKind::Interrupted | std::io::ErrorKind::WouldBlock) => {}
            Err(e) => break format!("serial read error: {e} ({:?})", e.kind()),
        }

        let now = Instant::now();
        session.tick(now);

        let silent = now.duration_since(last_data);
        if silent >= NO_DATA_RECONNECT_AFTER {
            break format!("no data received for {} s (device stalled or unplugged)", silent.as_secs());
        }
        if silent >= NO_DATA_WARN_AFTER {
            if due(&mut last_nodata_warn, now, WARN_REPEAT) {
                log_line(&cfg.log_file, "WARN", &format!(
                    "Port {} is open but no data has been received for {} s. Check that the receiver is powered and outputting NMEA, that no other program uses the port, and the baud rate ({})",
                    cfg.com_port, silent.as_secs(), cfg.baud));
            }
        } else if session.stats.bytes > 0 {
            let since_valid = now.duration_since(session.last_valid_nmea.unwrap_or(started));
            if since_valid >= NO_NMEA_WARN_AFTER && due(&mut last_nonmea_warn, now, WARN_REPEAT) {
                log_line(&cfg.log_file, "WARN", &format!(
                    "Receiving data ({} bytes, {} bad checksums) but no valid NMEA sentence for {} s: wrong baud rate (configured {}), or the receiver outputs a binary protocol only",
                    session.stats.bytes, session.stats.bad_checksum, since_valid.as_secs(), cfg.baud));
            }
        }

        if CONSOLE.load(Ordering::Relaxed) && now.duration_since(last_status) >= STATUS_INTERVAL {
            last_status = now;
            console_line(&session.status_line());
        }
    };

    SessionEnd::Lost(format!(
        "{reason}; this connection received {} bytes, {} lines, {} active / {} void RMC",
        session.stats.bytes, session.stats.lines, session.stats.rmc_active, session.stats.rmc_void))
}

fn gps_reader(cfg: Config, shared: Arc<Shared>, stop: Arc<AtomicBool>) {
    let log = cfg.log_file.clone();
    let mut attempt: u32 = 0;
    let mut last_error = String::new();
    let mut connected_before = false;
    while !stop.load(Ordering::Relaxed) {
        attempt += 1;
        match open_port(&cfg) {
            Ok(port) => {
                attempt = 0;
                last_error.clear();
                match read_session(&cfg, &shared, &stop, port, connected_before) {
                    SessionEnd::Stopped => { set_clock(&shared, None); return; }
                    SessionEnd::Lost(reason) => {
                        set_clock(&shared, None);
                        log_line(&log, "WARN", &format!("GPS connection lost: {reason}. NTP responses are suspended until valid GPS time is received again"));
                    }
                }
                connected_before = true;
                log_line(&log, "INFO", "Reconnecting to the GPS serial port in 2 s");
                if !sleep_interruptible(&stop, Duration::from_secs(2)) { return; }
                continue;
            }
            Err(e) => {
                set_clock(&shared, None);
                let msg = format!("Cannot open GPS serial port {}: {}{}", cfg.com_port, e, open_error_hint(&e));
                // Log the first occurrence of an error (and then once a minute) instead of every retry.
                if msg != last_error || attempt % 12 == 0 {
                    log_line(&log, "WARN", &msg);
                    let (present, ports) = available_ports_summary(&cfg.com_port);
                    log_line(&log, "WARN", &format!("Detected serial ports: {ports}"));
                    if !present {
                        log_line(&log, "WARN", &format!(
                            "{} is not among the detected ports (the list may be incomplete). Windows can assign a different COM number when the receiver is plugged into another USB port: update serial.port in the INI file, or re-run --install --com-port COMx",
                            cfg.com_port));
                    }
                    last_error = msg;
                } else {
                    console_line(&format!("Retrying GPS serial port {} (attempt {attempt})", cfg.com_port));
                }
            }
        }
        let delay = Duration::from_secs(u64::from(attempt.clamp(1, 5)));
        if !sleep_interruptible(&stop, delay) { return; }
    }
}

// ---------------------------------------------------------------------------------------------
// NTP server
// ---------------------------------------------------------------------------------------------

const NTP_UNIX_DELTA: u64 = 2_208_988_800;
fn ntp_timestamp(dt: NaiveDateTime) -> (u32, u32) {
    let unix = dt.and_utc().timestamp();
    let secs = (unix + NTP_UNIX_DELTA as i64) as u32;
    let nanos = dt.nanosecond() as u64;
    let frac = ((nanos << 32) / 1_000_000_000) as u32;
    (secs, frac)
}
fn put_ts(packet: &mut [u8], offset: usize, dt: NaiveDateTime) {
    let (s, f) = ntp_timestamp(dt);
    packet[offset..offset+4].copy_from_slice(&s.to_be_bytes());
    packet[offset+4..offset+8].copy_from_slice(&f.to_be_bytes());
}
fn read_ts(packet: &[u8], offset: usize) -> (u32, u32) {
    (u32::from_be_bytes(packet[offset..offset+4].try_into().unwrap()), u32::from_be_bytes(packet[offset+4..offset+8].try_into().unwrap()))
}

fn serve_ntp(cfg: &Config, shared: &Shared, stop: &AtomicBool) -> Result<(), String> {
    let addr = format!("{}:{}", cfg.bind, cfg.ntp_port);
    let socket = UdpSocket::bind(&addr).map_err(|e| {
        let hint = if e.kind() == std::io::ErrorKind::AddrInUse {
            " (address already in use: is the GPSNTP service or another instance already running? Use --stop first)"
        } else { "" };
        format!("Cannot bind NTP socket {addr}: {e}{hint}")
    })?;
    socket.set_read_timeout(Some(Duration::from_millis(500))).map_err(|e| e.to_string())?;
    log_line(&cfg.log_file, "INFO", &format!("NTP server listening on UDP {addr}"));

    let mut request = [0u8; 512];
    let mut consecutive_errors = 0u32;
    let mut last_ignored_log: Option<Instant> = None;
    let mut last_send_error_log: Option<Instant> = None;
    let mut first_response_sent = false;

    while !stop.load(Ordering::Relaxed) {
        let (len, peer) = match socket.recv_from(&mut request) {
            Ok(v) => { consecutive_errors = 0; v }
            Err(e) if matches!(e.kind(), std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut | std::io::ErrorKind::Interrupted) => continue,
            // Windows reports ICMP "port unreachable" from an earlier reply as a receive error on the next recv_from.
            // That is harmless and must not stop the server.
            Err(e) if matches!(e.kind(), std::io::ErrorKind::ConnectionReset | std::io::ErrorKind::ConnectionRefused) => continue,
            Err(e) => {
                consecutive_errors += 1;
                log_line(&cfg.log_file, "WARN", &format!("NTP socket receive error ({consecutive_errors}/20): {e}"));
                if consecutive_errors >= 20 { return Err(format!("NTP socket error: {e}")); }
                thread::sleep(Duration::from_millis(100));
                continue;
            }
        };
        let rx_at = Instant::now();
        if len < 48 { continue; }
        let version = (request[0] >> 3) & 0x07;
        let mode = request[0] & 0x07;
        if !(3..=4).contains(&version) || mode != 3 { continue; }
        // Reject all-zero client transmit timestamp.
        if read_ts(&request, 40) == (0, 0) { continue; }

        // Fail closed: answer only with valid, fresh GPS time.
        let gps = shared.clock.lock().ok().and_then(|g| g.clone())
            .filter(|g| rx_at.saturating_duration_since(g.sampled_at) <= cfg.max_age);
        let Some(gps) = gps else {
            shared.ntp_ignored.fetch_add(1, Ordering::Relaxed);
            if due(&mut last_ignored_log, rx_at, WARN_REPEAT) {
                log_line(&cfg.log_file, "INFO", &format!("NTP request from {peer} ignored: no valid, fresh GPS time available (fail-closed)"));
            }
            continue;
        };
        let Some(rx_time) = gps_time_at(&gps, rx_at) else { continue; };

        let mut response = [0u8; 48];
        response[0] = (version << 3) | 4; // LI=0, VN=client's version, mode 4 (server)
        response[1] = 1; // Stratum 1: GPS reference (valid fix required)
        response[2] = request[2]; // poll
        response[3] = (-10i8) as u8; // nominal clock precision; does not imply GPS accuracy
        // Conservative root dispersion: 250 ms, reflecting NMEA/USB timing uncertainty.
        response[8..12].copy_from_slice(&((0.25f64 * 65536.0) as u32).to_be_bytes());
        response[12..16].copy_from_slice(b"GPS\0");
        // Reference timestamp: most recent accepted GPS sample.
        put_ts(&mut response, 16, gps.utc_at_sample);
        // Origin timestamp copied from client's transmit timestamp.
        response[24..32].copy_from_slice(&request[40..48]);
        put_ts(&mut response, 32, rx_time);
        let tx_time = gps_time_at(&gps, Instant::now()).unwrap_or(rx_time);
        put_ts(&mut response, 40, tx_time);

        match socket.send_to(&response, peer) {
            Ok(_) => {
                shared.ntp_served.fetch_add(1, Ordering::Relaxed);
                if !first_response_sent {
                    first_response_sent = true;
                    log_line(&cfg.log_file, "INFO", &format!("First NTP response sent to {peer}"));
                } else if VERBOSE.load(Ordering::Relaxed) {
                    console_line(&format!("NTP request from {peer} (v{version}) answered"));
                }
            }
            Err(e) => {
                if due(&mut last_send_error_log, rx_at, WARN_REPEAT) {
                    log_line(&cfg.log_file, "WARN", &format!("Cannot send NTP response to {peer}: {e}"));
                }
            }
        }
    }
    Ok(())
}

// ---------------------------------------------------------------------------------------------
// Application
// ---------------------------------------------------------------------------------------------

fn run_app(config_path: PathBuf, stop: Arc<AtomicBool>) -> Result<(), String> {
    let cfg = parse_ini(&config_path)?;
    let log_path = if cfg.log_file.is_absolute() { cfg.log_file.clone() } else { config_path.parent().unwrap_or(Path::new(".")).join(&cfg.log_file) };
    LOG_LEVEL.store(cfg.level, Ordering::Relaxed);
    log_line(&log_path, "INFO", &format!("GPSNTP {} starting (GPS-only; no system-clock fallback)", env!("CARGO_PKG_VERSION")));
    log_line(&log_path, "INFO", &format!("Configuration file: {}", config_path.display()));
    log_line(&log_path, "INFO", &format!(
        "Settings: GPS port {} at {} baud, NTP UDP {}:{}, max GPS age {} s",
        cfg.com_port, cfg.baud, cfg.bind, cfg.ntp_port, cfg.max_age.as_secs()));
    if CONSOLE.load(Ordering::Relaxed) {
        log_line(&log_path, "INFO", &format!("Log file: {}", log_path.display()));
        log_line(&log_path, "INFO", "Console mode: press Ctrl+C to stop. Use --verbose to also show raw NMEA sentences and every NTP request");
    }

    let shared = Arc::new(Shared::default());
    let mut reader_cfg = cfg.clone();
    reader_cfg.log_file = log_path.clone();
    let reader_shared = Arc::clone(&shared);
    let reader_stop = Arc::clone(&stop);
    let reader = thread::Builder::new()
        .name("gps-reader".into())
        .spawn(move || gps_reader(reader_cfg, reader_shared, reader_stop))
        .map_err(|e| format!("Cannot start GPS reader thread: {e}"))?;

    let mut server_cfg = cfg;
    server_cfg.log_file = log_path.clone();
    let result = serve_ntp(&server_cfg, &shared, &stop);
    // (A fatal error is reported by the caller: printed in console mode, logged by the service wrapper.)
    // Stop the reader as well (relevant when the NTP server failed, e.g. the UDP port is already in use).
    stop.store(true, Ordering::Relaxed);
    let _ = reader.join();
    log_line(&log_path, "INFO", "GPSNTP stopped");
    result
}

fn run_console(verbose: bool) -> Result<(), String> {
    CONSOLE.store(true, Ordering::Relaxed);
    VERBOSE.store(verbose, Ordering::Relaxed);
    let config = config_path_from_args();
    let stop = Arc::new(AtomicBool::new(false));
    let signal_stop = Arc::clone(&stop);
    if let Err(e) = ctrlc::set_handler(move || {
        println!("\nCtrl+C received, shutting down...");
        signal_stop.store(true, Ordering::Relaxed);
    }) {
        eprintln!("GPSNTP: warning: cannot install the Ctrl+C handler: {e}");
    }
    run_app(config, stop)
}

fn config_path_from_args() -> PathBuf {
    let args: Vec<String> = env::args().collect();
    if let Some(i) = args.iter().position(|a| a == "--config") { if let Some(p) = args.get(i+1) { return PathBuf::from(p); } }
    #[cfg(windows)] { return PathBuf::from(r"C:\ProgramData\GPSNTP\gpsntp.ini"); }
    #[cfg(not(windows))] { PathBuf::from("gpsntp.ini") }
}

#[cfg(windows)]
mod service_management {
    use super::*;
    use std::{process::{Command, Stdio}, os::windows::process::CommandExt};

    const CREATE_NO_WINDOW: u32 = 0x08000000;
    const INSTALL_DIR: &str = r"C:\ProgramData\GPSNTP";
    const CONFIG_FILE: &str = "gpsntp.ini";

    fn run_sc(args: &[&str]) -> Result<String, String> {
        let output = Command::new("sc.exe").args(args).creation_flags(CREATE_NO_WINDOW)
            .stdin(Stdio::null()).output().map_err(|e| format!("Could not run Service Control (sc.exe): {e}"))?;
        let stdout = String::from_utf8_lossy(&output.stdout).to_string();
        let stderr = String::from_utf8_lossy(&output.stderr).to_string();
        if !output.status.success() {
            return Err(format!("Windows service command failed: {}{}", stdout.trim(), stderr.trim()));
        }
        Ok(format!("{}{}", stdout, stderr))
    }

    fn require_admin() -> Result<(), String> {
        let output = Command::new("net.exe").args(["session"]).creation_flags(CREATE_NO_WINDOW)
            .stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null()).status()
            .map_err(|e| format!("Unable to check administrator privileges: {e}"))?;
        if output.success() { Ok(()) } else { Err("Administrator privileges are required. Open Windows Terminal or Command Prompt as Administrator and retry.".into()) }
    }

    /// True when the installed GPSNTP service is currently running (it would hold the COM port and UDP port).
    pub fn service_is_running() -> bool {
        run_sc(&["query", SERVICE_NAME]).map(|s| s.contains("RUNNING")).unwrap_or(false)
    }

    fn install_dir() -> PathBuf { PathBuf::from(INSTALL_DIR) }
    fn installed_exe() -> PathBuf { install_dir().join("gpsntp.exe") }
    fn config_file() -> PathBuf { install_dir().join(CONFIG_FILE) }

    fn set_ini_value(path: &Path, section: &str, key: &str, value: &str) -> Result<(), String> {
        let contents = read_text_file(path).map_err(|e| format!("Cannot read configuration: {e}"))?;
        let mut output = Vec::new();
        let mut current_section = String::new();
        let mut found_section = false;
        let mut found_key = false;
        for line in contents.lines() {
            let trimmed = line.trim();
            if trimmed.starts_with('[') && trimmed.ends_with(']') {
                if current_section.eq_ignore_ascii_case(section) && !found_key {
                    output.push(format!("{}={}", key, value));
                    found_key = true;
                }
                current_section = trimmed[1..trimmed.len()-1].trim().to_string();
                if current_section.eq_ignore_ascii_case(section) { found_section = true; }
                output.push(line.to_string());
            } else if current_section.eq_ignore_ascii_case(section)
                && trimmed.split_once('=').is_some_and(|(k, _)| k.trim().eq_ignore_ascii_case(key)) {
                output.push(format!("{}={}", key, value));
                found_key = true;
            } else {
                output.push(line.to_string());
            }
        }
        if current_section.eq_ignore_ascii_case(section) && !found_key {
            output.push(format!("{}={}", key, value));
        }
        if !found_section {
            if !output.is_empty() && !output.last().is_some_and(|line| line.is_empty()) { output.push(String::new()); }
            output.push(format!("[{}]", section));
            output.push(format!("{}={}", key, value));
        }
        fs::write(path, output.join("\r\n") + "\r\n").map_err(|e| format!("Cannot update configuration: {e}"))
    }

    pub fn install(com_port: Option<&str>, udp_port: Option<u16>) -> Result<(), String> {
        require_admin()?;
        let com_port = com_port.map(|p| p.trim().trim_start_matches(r"\\.\"));
        if let Some(port) = com_port {
            if port.is_empty() { return Err("--com-port requires a COM port such as COM3.".into()); }
        }
        if udp_port == Some(0) { return Err("--udp-port must be between 1 and 65535.".into()); }
        // Stop/remove an older service before replacing its executable.
        let _ = run_sc(&["stop", SERVICE_NAME]);
        let _ = run_sc(&["delete", SERVICE_NAME]);
        for _ in 0..20 {
            if run_sc(&["query", SERVICE_NAME]).is_err() { break; }
            thread::sleep(Duration::from_millis(250));
        }
        if run_sc(&["query", SERVICE_NAME]).is_ok() {
            return Err("The previous GPSNTP service is still being removed. Wait a few seconds and run --install again.".into());
        }
        fs::create_dir_all(install_dir()).map_err(|e| format!("Cannot create {}: {e}", INSTALL_DIR))?;
        let source = env::current_exe().map_err(|e| format!("Cannot locate the running executable: {e}"))?;
        let destination = installed_exe();
        // Compare canonical paths so that running the installed copy (possibly with different casing) does not copy a file onto itself.
        let same_file = match (fs::canonicalize(&source), fs::canonicalize(&destination)) { (Ok(a), Ok(b)) => a == b, _ => false };
        if !same_file {
            fs::copy(&source, &destination).map_err(|e| format!("Cannot copy GPSNTP to {}: {e}", destination.display()))?;
        }
        if !config_file().exists() {
            fs::write(config_file(), DEFAULT_CONFIG).map_err(|e| format!("Cannot create default configuration: {e}"))?;
        }
        if let Some(port) = com_port { set_ini_value(&config_file(), "serial", "port", port)?; }
        if let Some(port) = udp_port { set_ini_value(&config_file(), "ntp", "port", &port.to_string())?; }
        let bin_path = format!("\"{}\" --service", destination.display());
        run_sc(&["create", SERVICE_NAME, "binPath=", &bin_path, "start=", "auto", "DisplayName=", "GPSNTP - GPS NTP Server"])?;
        run_sc(&["description", SERVICE_NAME, "Provides GPS-disciplined NTP time on the local network. No system-clock fallback."])?;
        run_sc(&["start", SERVICE_NAME])?;

        // `sc start` returns while the service is still starting: confirm that it really reaches RUNNING.
        let mut running = false;
        for _ in 0..10 {
            thread::sleep(Duration::from_millis(500));
            match run_sc(&["query", SERVICE_NAME]) {
                Ok(s) if s.contains("RUNNING") => { running = true; break; }
                Ok(s) if s.contains("STOPPED") => break,
                _ => {}
            }
        }
        let log_path = format!("{}\\gpsntp.log", INSTALL_DIR);
        if running {
            println!("GPSNTP installed and started successfully.");
        } else {
            println!("GPSNTP was installed, but the service is not running. Check the log file for the reason.");
        }
        println!("Executable: {}\nConfiguration: {}\nLog file: {}", destination.display(), config_file().display(), log_path);
        if let Some(port) = com_port { println!("GPS COM port: {}", port); }
        if let Some(port) = udp_port { println!("NTP UDP port: {}", port); }
        if let Some(port) = com_port {
            let (present, ports) = available_ports_summary(port);
            if !present {
                println!("Warning: {port} was not found among the detected serial ports ({ports}). The service keeps retrying, but check the COM number with 'gpsntp.exe --list-ports'.");
            }
        }
        println!("Tip: to watch the GPS connection live, run 'gpsntp.exe --stop' and then 'gpsntp.exe --console'.");
        Ok(())
    }

    pub fn uninstall() -> Result<(), String> {
        require_admin()?;
        let _ = run_sc(&["stop", SERVICE_NAME]);
        thread::sleep(Duration::from_millis(700));
        run_sc(&["delete", SERVICE_NAME])?;
        println!("GPSNTP service removed. Configuration and log files were kept in {}.", INSTALL_DIR);
        Ok(())
    }

    pub fn start() -> Result<(), String> { require_admin()?; run_sc(&["start", SERVICE_NAME]).map(|s| print!("{s}")) }
    pub fn stop() -> Result<(), String> { require_admin()?; run_sc(&["stop", SERVICE_NAME]).map(|s| print!("{s}")) }
    pub fn status() -> Result<(), String> { run_sc(&["query", SERVICE_NAME]).map(|s| print!("{s}")) }
}

#[cfg(windows)]
mod win_service {
    use super::*;
    use std::{ffi::OsString, sync::mpsc};
    use windows_service::{define_windows_service, service::{ServiceControl, ServiceControlAccept, ServiceExitCode, ServiceState, ServiceStatus, ServiceType}, service_control_handler::{self, ServiceControlHandlerResult}, service_dispatcher};

    define_windows_service!(ffi_service_main, service_main);
    pub fn dispatch() -> Result<(), String> { service_dispatcher::start(SERVICE_NAME, ffi_service_main).map_err(|e| e.to_string()) }

    /// Notifies the service main thread when the worker ends for any reason, including a panic.
    struct NotifyOnDrop(mpsc::Sender<()>);
    impl Drop for NotifyOnDrop {
        fn drop(&mut self) { let _ = self.0.send(()); }
    }

    fn service_main(_args: Vec<OsString>) {
        let (tx, rx) = mpsc::channel::<()>();
        let handler_tx = tx.clone();
        let handler = move |control| -> ServiceControlHandlerResult {
            match control {
                ServiceControl::Stop | ServiceControl::Shutdown => { let _ = handler_tx.send(()); ServiceControlHandlerResult::NoError },
                ServiceControl::Interrogate => ServiceControlHandlerResult::NoError,
                _ => ServiceControlHandlerResult::NotImplemented,
            }
        };
        let status = match service_control_handler::register(SERVICE_NAME, handler) { Ok(s) => s, Err(_) => return };
        let _ = status.set_service_status(ServiceStatus { service_type: ServiceType::OWN_PROCESS, current_state: ServiceState::Running, controls_accepted: ServiceControlAccept::STOP | ServiceControlAccept::SHUTDOWN, exit_code: ServiceExitCode::Win32(0), checkpoint: 0, wait_hint: Duration::default(), process_id: None });
        let stop = Arc::new(AtomicBool::new(false));
        let worker_stop = Arc::clone(&stop);
        let config = config_path_from_args();
        let worker_tx = tx.clone();
        let worker = thread::spawn(move || {
            let _notify = NotifyOnDrop(worker_tx);
            if let Err(e) = run_app(config.clone(), Arc::clone(&worker_stop)) {
                let fallback = config.parent().unwrap_or(Path::new("C:\\ProgramData\\GPSNTP")).join("gpsntp.log");
                log_line(&fallback, "ERROR", &e);
            }
        });
        let _ = rx.recv();
        stop.store(true, Ordering::Relaxed);
        let _ = worker.join();
        let _ = status.set_service_status(ServiceStatus { service_type: ServiceType::OWN_PROCESS, current_state: ServiceState::Stopped, controls_accepted: ServiceControlAccept::empty(), exit_code: ServiceExitCode::Win32(0), checkpoint: 0, wait_hint: Duration::default(), process_id: None });
    }
}

fn option_value<'a>(args: &'a [String], option: &str) -> Option<&'a str> {
    args.iter().position(|a| a == option)
        .and_then(|i| args.get(i + 1))
        .filter(|value| !value.starts_with("--"))
        .map(String::as_str)
}

fn print_usage() {
    println!("GPSNTP - GPS-backed NTP server for Windows by Filip Jonckers (ON4FF)");
    println!();
    println!("Usage:");
    println!("  gpsntp.exe                 Run the Windows service dispatcher (service mode)");
    println!("  gpsntp.exe --console       Run interactively for testing (verbose connection/fix messages)");
    println!("  gpsntp.exe --console --verbose   Also show every raw NMEA sentence and NTP request");
    println!("  gpsntp.exe --list-ports    List the detected serial (COM) ports");
    println!("  gpsntp.exe --install [--com-port COM5] [--udp-port 11123]  Install and start service (Administrator)");
    println!("  gpsntp.exe --uninstall    Stop and remove the Windows service (Administrator)");
    println!("  gpsntp.exe --start        Start the installed service (Administrator)");
    println!("  gpsntp.exe --stop         Stop the installed service (Administrator)");
    println!("  gpsntp.exe --status       Display Windows service status");
    println!("  gpsntp.exe --config PATH  Use a custom INI file in console mode");
    println!();
    println!("Install options:");
    println!("  --com-port COM5          Set GPS serial port in the installed INI file");
    println!("  --udp-port 11123         Set NTP UDP port (default: 11123)");
    println!();
    println!(r"Default install directory: C:\ProgramData\GPSNTP");
    println!("Default NTP endpoint: UDP 0.0.0.0:11123");
}

fn main() {
    let args: Vec<String> = env::args().skip(1).collect();
    let has = |option: &str| args.iter().any(|a| a == option);
    if has("--help") || has("-h") {
        print_usage();
        return;
    }
    if has("--list-ports") {
        print_ports();
        return;
    }
    #[cfg(windows)] {
        let action: Result<(), String> = if has("--install") {
            if has("--com-port") && option_value(&args, "--com-port").is_none() {
                eprintln!("GPSNTP: --com-port requires a value such as COM5.");
                std::process::exit(2);
            }
            if has("--udp-port") && option_value(&args, "--udp-port").is_none() {
                eprintln!("GPSNTP: --udp-port requires a value between 1 and 65535.");
                std::process::exit(2);
            }
            let udp_port = match option_value(&args, "--udp-port") {
                Some(value) => match value.parse::<u16>() { Ok(port) if port != 0 => Some(port), _ => { eprintln!("GPSNTP: --udp-port must be an integer between 1 and 65535."); std::process::exit(2); } },
                None => None,
            };
            service_management::install(option_value(&args, "--com-port"), udp_port)
        }
            else if has("--uninstall") { service_management::uninstall() }
            else if has("--start") { service_management::start() }
            else if has("--stop") { service_management::stop() }
            else if has("--status") { service_management::status() }
            else if has("--console") {
                if service_management::service_is_running() {
                    eprintln!("GPSNTP: warning: the GPSNTP Windows service is running. It holds the GPS COM port and the NTP UDP port, so this console instance cannot open them. Run 'gpsntp.exe --stop' first.");
                }
                run_console(has("--verbose"))
            } else if has("--service") || args.is_empty() {
                win_service::dispatch()
            } else { Err("Unknown option. Use --help for usage.".into()) };
        if let Err(e) = action { eprintln!("GPSNTP: {e}"); std::process::exit(1); }
    }
    #[cfg(not(windows))] {
        if has("--console") {
            if let Err(e) = run_console(has("--verbose")) { eprintln!("GPSNTP: {e}"); std::process::exit(1); }
        } else { eprintln!("GPSNTP currently targets Windows. Use --help for usage."); std::process::exit(1); }
    }
}


#[cfg(test)]
mod tests {
    use super::*;

    /// Builds a complete NMEA sentence ("$payload*XX") with the correct checksum.
    fn nmea(payload: &str) -> String {
        format!("${}*{:02X}", payload, payload.bytes().fold(0u8, |acc, b| acc ^ b))
    }

    fn test_config() -> Config {
        Config {
            com_port: "COM1".into(),
            baud: 9600,
            bind: "127.0.0.1".into(),
            ntp_port: 11123,
            max_age: Duration::from_secs(3),
            log_file: env::temp_dir().join("gpsntp-unit-test.log"),
            level: 0, // keep the test log file empty
        }
    }

    #[test]
    fn accepts_valid_active_rmc() {
        let parsed = parse_rmc("$GPRMC,123519,A,4807.038,N,01131.000,E,022.4,084.4,230394,003.1,W*6A\r\n").unwrap();
        assert_eq!(parsed.format("%Y-%m-%d %H:%M:%S").to_string(), "1994-03-23 12:35:19");
    }

    #[test]
    fn rejects_void_rmc() {
        let sentence = "$GPRMC,123519,V,,,,,,,230394,,,N*51";
        assert!(parse_rmc(sentence).is_none());
        assert!(is_void_rmc(sentence));
    }

    #[test]
    fn rejects_bad_checksum() {
        assert!(parse_rmc("$GPRMC,123519,A,4807.038,N,01131.000,E,022.4,084.4,230394,003.1,W*00").is_none());
    }

    #[test]
    fn converts_unix_epoch_to_ntp_epoch() {
        let dt = NaiveDate::from_ymd_opt(1970, 1, 1).unwrap().and_hms_opt(0, 0, 0).unwrap();
        assert_eq!(ntp_timestamp(dt), (2_208_988_800u32, 0));
    }

    #[test]
    fn parses_fractional_seconds() {
        let s = nmea("GNRMC,123519.50,A,4807.038,N,01131.000,E,022.4,084.4,230394,003.1,W,A");
        let parsed = parse_rmc(&s).unwrap();
        assert_eq!(parsed.nanosecond(), 500_000_000);
    }

    #[test]
    fn active_status_with_invalid_mode_is_void() {
        let s = nmea("GNRMC,123519.00,A,4807.038,N,01131.000,E,022.4,084.4,230394,003.1,W,N");
        assert!(parse_rmc(&s).is_none());
        assert!(is_void_rmc(&s));
    }

    #[test]
    fn malformed_input_never_panics() {
        assert!(!nmea_checksum_ok("$GPRMC,1*é"));
        assert!(!nmea_checksum_ok("$GPRMC,1*"));
        assert!(!nmea_checksum_ok("$GPRMC,1*Z"));
        assert!(parse_rmc(&nmea("GPRMC,12é519,A,,,,,,,230394,,")).is_none());
        assert!(parse_rmc(&nmea("GPRMC,123519,A,,,,,,,23é394,,")).is_none());
    }

    #[test]
    fn reads_satellites_used_from_gga() {
        assert_eq!(gga_satellites_used("$GPGGA,214751.00,,,,,0,00,99.99,,,,,,*62"), Some(0));
        assert_eq!(gga_satellites_used("$GNGGA,123519,4807.038,N,01131.000,E,1,08,0.9,545.4,M,46.9,M,,*47"), Some(8));
        assert_eq!(gga_satellites_used("$GPRMC,123519,A,4807.038,N,01131.000,E,022.4,084.4,230394,003.1,W*6A"), None);
    }

    #[test]
    fn status_line_is_short_enough_for_80_columns() {
        let cfg = test_config();
        let shared = Shared::default();
        let mut session = Session::new(&cfg, &shared);
        session.stats.rmc_void = 124;
        session.sats_used = Some(0);
        let no_fix = session.status_line();
        assert_eq!(no_fix, "COM1 | RMC 0A/124V | fix none | sats 0 | NTP off | req 0/0");
        // Typical running line (the console prefix "HH:MM:SS " takes 9 more columns).
        session.serving = true;
        session.stats.rmc_active = 600;
        session.stats.rmc_void = 4;
        session.sats_used = Some(8);
        set_clock(&shared, Some(GpsClock { utc_at_sample: NaiveDate::from_ymd_opt(2026, 12, 11).unwrap().and_hms_opt(21, 47, 55).unwrap(), sampled_at: Instant::now() }));
        let typical = session.status_line();
        assert!(typical.len() + 9 <= 80, "{typical}");
        // Extreme counters plus checksum errors still stay on one line of a 100-column window.
        session.stats.rmc_active = 99_999;
        session.stats.bad_checksum = 12;
        let worst = session.status_line();
        assert!(worst.len() + 9 <= 100, "{worst}");
    }

    #[test]
    fn extracts_sentence_id() {
        assert_eq!(sentence_id("$GNGGA,1,2*00"), "GNGGA");
        assert_eq!(sentence_id("$GPTXT*00"), "GPTXT");
    }

    #[test]
    fn ini_with_utf8_bom_is_parsed() {
        let path = env::temp_dir().join(format!("gpsntp-bom-{}.ini", std::process::id()));
        fs::write(&path, b"\xEF\xBB\xBF[serial]\r\nport=\\\\.\\COM7\r\nbaud=4800\r\n").unwrap();
        let cfg = parse_ini(&path).unwrap();
        let _ = fs::remove_file(&path);
        assert_eq!(cfg.com_port, "COM7");
        assert_eq!(cfg.baud, 4800);
        assert_eq!(cfg.max_age, Duration::from_secs(3));
        assert_eq!(cfg.ntp_port, 11123);
    }

    #[test]
    fn ini_with_utf16_is_parsed() {
        let path = env::temp_dir().join(format!("gpsntp-utf16-{}.ini", std::process::id()));
        let mut bytes = vec![0xFF, 0xFE];
        for unit in "[serial]\r\nport=COM9\r\n".encode_utf16() { bytes.extend_from_slice(&unit.to_le_bytes()); }
        fs::write(&path, bytes).unwrap();
        let cfg = parse_ini(&path).unwrap();
        let _ = fs::remove_file(&path);
        assert_eq!(cfg.com_port, "COM9");
    }

    #[test]
    fn ini_rejects_invalid_values() {
        let path = env::temp_dir().join(format!("gpsntp-bad-{}.ini", std::process::id()));
        fs::write(&path, "[ntp]\nmax_age_seconds=99\n").unwrap();
        assert!(parse_ini(&path).is_err());
        fs::write(&path, "[ntp]\nbind=not-an-ip\n").unwrap();
        assert!(parse_ini(&path).is_err());
        fs::write(&path, "[logging]\nlevel=loud\n").unwrap();
        assert!(parse_ini(&path).is_err());
        let _ = fs::remove_file(&path);
    }

    #[test]
    fn fix_lifecycle_is_published_to_ntp_clock() {
        let cfg = test_config();
        let shared = Shared::default();
        let mut session = Session::new(&cfg, &shared);
        let rmc = |time: &str, status: &str| nmea(&format!("GPRMC,{time},{status},4807.038,N,01131.000,E,022.4,084.4,110126,003.1,W"));

        // No fix yet: nothing published.
        session.on_line(rmc("123519", "V").as_bytes());
        assert!(shared.clock.lock().unwrap().is_none());

        // First active sample only primes; the second consistent one is served.
        session.on_line(rmc("123520", "A").as_bytes());
        assert!(shared.clock.lock().unwrap().is_none());
        session.on_line(rmc("123521", "A").as_bytes());
        assert!(shared.clock.lock().unwrap().is_some());
        assert!(session.serving);

        // Fix lost: clock cleared immediately (fail closed).
        session.on_line(rmc("123522", "V").as_bytes());
        assert!(shared.clock.lock().unwrap().is_none());
        assert!(!session.serving);
    }

    #[test]
    fn partial_and_garbage_input_is_tolerated() {
        let cfg = test_config();
        let shared = Shared::default();
        let mut session = Session::new(&cfg, &shared);
        session.on_line(b"\xFF\xFE\x00garbage");
        session.on_line(b"$GPRMC,truncated");
        session.on_line(b"");
        assert!(shared.clock.lock().unwrap().is_none());
    }

    #[test]
    fn implausible_gps_date_is_not_served() {
        let cfg = test_config();
        let shared = Shared::default();
        let mut session = Session::new(&cfg, &shared);
        // 2006 date as produced by a receiver with a week-number rollover bug.
        let rmc = |time: &str| nmea(&format!("GPRMC,{time},A,4807.038,N,01131.000,E,022.4,084.4,110106,003.1,W"));
        session.on_line(rmc("123520").as_bytes());
        session.on_line(rmc("123521").as_bytes());
        assert!(shared.clock.lock().unwrap().is_none());
        assert!(!session.serving);
    }

    #[test]
    fn time_jump_requires_repriming() {
        let cfg = test_config();
        let shared = Shared::default();
        let mut session = Session::new(&cfg, &shared);
        let rmc = |time: &str| nmea(&format!("GPRMC,{time},A,4807.038,N,01131.000,E,022.4,084.4,110126,003.1,W"));
        session.on_line(rmc("123520").as_bytes());
        session.on_line(rmc("123521").as_bytes());
        assert!(session.serving);
        session.on_line(rmc("130000").as_bytes()); // +27 minutes
        assert!(shared.clock.lock().unwrap().is_none());
        assert!(!session.serving);
        session.on_line(rmc("130001").as_bytes());
        assert!(session.serving);
    }
}
