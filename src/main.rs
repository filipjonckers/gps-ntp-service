#![cfg_attr(not(windows), allow(dead_code))]

use chrono::{NaiveDate, NaiveDateTime, Timelike};
use std::{
    env,
    fs::{self, OpenOptions},
    io::{BufRead, BufReader, Write},
    net::UdpSocket,
    path::{Path, PathBuf},
    sync::{Arc, Mutex, atomic::{AtomicBool, Ordering}},
    thread,
    time::{Duration, Instant},
};

const SERVICE_NAME: &str = "GPSNTP";
const DEFAULT_CONFIG: &str = r#"; GPSNTP configuration
; Only valid, recent GPS RMC fixes are served. No system-clock fallback.

[serial]
port=COM3
baud=9600

[ntp]
bind=0.0.0.0
port=11123
max_age_seconds=10

[logging]
level=info
file=gpsntp.log
"#;

#[derive(Clone)]
struct Config {
    com_port: String,
    baud: u32,
    bind: String,
    ntp_port: u16,
    max_age: Duration,
    log_file: PathBuf,
}

#[derive(Clone)]
struct GpsClock {
    utc_at_sample: NaiveDateTime,
    sampled_at: Instant,
    last_sentence_at: Instant,
}

fn log_line(path: &Path, level: &str, message: &str) {
    let stamp = chrono::Local::now().format("%Y-%m-%d %H:%M:%S");
    if let Some(parent) = path.parent() { let _ = fs::create_dir_all(parent); }
    if let Ok(mut f) = OpenOptions::new().create(true).append(true).open(path) {
        let _ = writeln!(f, "{} [{}] {}", stamp, level, message);
    }
}

fn parse_ini(path: &Path) -> Result<Config, String> {
    if !path.exists() {
        if let Some(parent) = path.parent() { fs::create_dir_all(parent).map_err(|e| e.to_string())?; }
        fs::write(path, DEFAULT_CONFIG).map_err(|e| e.to_string())?;
    }
    let contents = fs::read_to_string(path).map_err(|e| format!("Cannot read {}: {e}", path.display()))?;
    let mut section = String::new();
    let mut values = std::collections::HashMap::<String, String>::new();
    for raw in contents.lines() {
        let line = raw.trim();
        if line.is_empty() || line.starts_with(';') || line.starts_with('#') { continue; }
        if line.starts_with('[') && line.ends_with(']') { section = line[1..line.len()-1].trim().to_ascii_lowercase(); continue; }
        if let Some((k, v)) = line.split_once('=') { values.insert(format!("{}.{}", section, k.trim().to_ascii_lowercase()), v.trim().to_string()); }
    }
    let get = |key: &str, default: &str| values.get(key).map(String::as_str).unwrap_or(default);
    let baud = get("serial.baud", "9600").parse().map_err(|_| "serial.baud must be an integer".to_string())?;
    let ntp_port: u16 = get("ntp.port", "11123").parse().map_err(|_| "ntp.port must be between 1 and 65535".to_string())?;
    if ntp_port == 0 { return Err("ntp.port cannot be 0".into()); }
    let max_age: u64 = get("ntp.max_age_seconds", "10").parse().map_err(|_| "ntp.max_age_seconds must be an integer".to_string())?;
    if !(1..=60).contains(&max_age) { return Err("ntp.max_age_seconds must be 1..60".into()); }
    Ok(Config {
        com_port: get("serial.port", "COM3").to_string(), baud,
        bind: get("ntp.bind", "0.0.0.0").to_string(), ntp_port,
        max_age: Duration::from_secs(max_age),
        log_file: PathBuf::from(get("logging.file", "gpsntp.log")),
    })
}

fn nmea_checksum_ok(line: &str) -> bool {
    let s = line.trim();
    let Some(body) = s.strip_prefix('$') else { return false; };
    let Some((payload, checksum)) = body.split_once('*') else { return false; };
    if checksum.len() < 2 { return false; }
    let expected = match u8::from_str_radix(&checksum[..2], 16) { Ok(v) => v, Err(_) => return false };
    payload.bytes().fold(0u8, |acc, b| acc ^ b) == expected
}

fn is_void_rmc(line: &str) -> bool {
    if !nmea_checksum_ok(line) { return false; }
    let Some(body) = line.trim().strip_prefix('$').and_then(|s| s.split('*').next()) else { return false; };
    let fields: Vec<&str> = body.split(',').collect();
    fields.len() >= 3 && fields[0].ends_with("RMC") && fields[2] == "V"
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

fn gps_reader(cfg: Config, clock: Arc<Mutex<Option<GpsClock>>>, stop: Arc<AtomicBool>) {
    let mut last_utc: Option<NaiveDateTime> = None;
    while !stop.load(Ordering::Relaxed) {
        match serialport::new(&cfg.com_port, cfg.baud).timeout(Duration::from_millis(500)).open() {
            Ok(port) => {
                log_line(&cfg.log_file, "INFO", &format!("GPS serial port {} opened at {} baud", cfg.com_port, cfg.baud));
                let mut reader = BufReader::new(port);
                loop {
                    if stop.load(Ordering::Relaxed) { return; }
                    let mut line = String::new();
                    match reader.read_line(&mut line) {
                        Ok(0) => continue,
                        Ok(_) => {
                            if is_void_rmc(&line) {
                                if let Ok(mut g) = clock.lock() { *g = None; }
                                last_utc = None;
                            } else if let Some(utc) = parse_rmc(&line) {
                                let now = Instant::now();
                                // Require two consecutive, plausible active RMC samples before serving.
                                match last_utc {
                                    Some(previous) => {
                                        let delta = utc.signed_duration_since(previous).num_milliseconds();
                                        if (0..=10_000).contains(&delta) {
                                            if let Ok(mut g) = clock.lock() { *g = Some(GpsClock { utc_at_sample: utc, sampled_at: now, last_sentence_at: now }); }
                                        } else {
                                            if let Ok(mut g) = clock.lock() { *g = None; }
                                            log_line(&cfg.log_file, "WARN", "GPS time jump detected; re-priming from consecutive RMC sentences");
                                        }
                                    }
                                    None => {
                                        if let Ok(mut g) = clock.lock() { *g = None; }
                                        log_line(&cfg.log_file, "INFO", "Received first active RMC sample; waiting for the next consistent sample");
                                    }
                                }
                                last_utc = Some(utc);
                            }
                        }
                        Err(e) if e.kind() == std::io::ErrorKind::TimedOut => {},
                        Err(e) => { log_line(&cfg.log_file, "WARN", &format!("GPS serial read failed: {e}")); break; }
                    }
                }
            }
            Err(e) => log_line(&cfg.log_file, "WARN", &format!("Cannot open GPS port {}: {e}", cfg.com_port)),
        }
        if let Ok(mut g) = clock.lock() { *g = None; }
        for _ in 0..10 { if stop.load(Ordering::Relaxed) { return; } thread::sleep(Duration::from_millis(500)); }
    }
}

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
fn serve_ntp(cfg: Config, clock: Arc<Mutex<Option<GpsClock>>>, stop: Arc<AtomicBool>) -> Result<(), String> {
    let addr = format!("{}:{}", cfg.bind, cfg.ntp_port);
    let socket = UdpSocket::bind(&addr).map_err(|e| format!("Cannot bind NTP socket {addr}: {e}"))?;
    socket.set_read_timeout(Some(Duration::from_millis(500))).map_err(|e| e.to_string())?;
    log_line(&cfg.log_file, "INFO", &format!("NTP server listening on UDP {addr}"));
    let mut request = [0u8; 512];
    while !stop.load(Ordering::Relaxed) {
        let (len, peer) = match socket.recv_from(&mut request) {
            Ok(v) => v,
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock || e.kind() == std::io::ErrorKind::TimedOut => continue,
            Err(e) => return Err(format!("NTP socket error: {e}")),
        };
        if len < 48 { continue; }
        let version = (request[0] >> 3) & 0x07;
        let mode = request[0] & 0x07;
        if !(3..=4).contains(&version) || mode != 3 { continue; }
        let gps = clock.lock().ok().and_then(|g| g.clone());
        let Some(gps) = gps else { continue; };
        if gps.last_sentence_at.elapsed() > cfg.max_age { continue; }
        let Some(now) = gps.utc_at_sample.checked_add_signed(chrono::Duration::from_std(gps.sampled_at.elapsed()).unwrap_or_default()) else { continue; };
        let mut response = [0u8; 48];
        response[0] = (0 << 6) | (4 << 3) | 4; // LI=0, VN=4, server mode=4
        response[1] = 1; // Stratum 1: GPS reference (valid fix required)
        response[2] = request[2]; // poll
        response[3] = (-10i8) as u8; // nominal clock precision; does not imply GPS accuracy
        response[12..16].copy_from_slice(b"GPS\0");
        // Conservative root dispersion: 250 ms, reflecting NMEA/USB timing uncertainty.
        response[8..12].copy_from_slice(&((0.25f64 * 65536.0) as u32).to_be_bytes());
        // Reference timestamp: most recent accepted GPS sample.
        put_ts(&mut response, 16, gps.utc_at_sample);
        // Origin timestamp copied from client's transmit timestamp.
        response[24..32].copy_from_slice(&request[40..48]);
        put_ts(&mut response, 32, now);
        put_ts(&mut response, 40, now);
        // Reject all-zero client transmit timestamp.
        if read_ts(&request, 40) == (0, 0) { continue; }
        let _ = socket.send_to(&response, peer);
    }
    Ok(())
}

fn run_app(config_path: PathBuf, stop: Arc<AtomicBool>) -> Result<(), String> {
    let cfg = parse_ini(&config_path)?;
    let log_path = if cfg.log_file.is_absolute() { cfg.log_file.clone() } else { config_path.parent().unwrap_or(Path::new(".")).join(&cfg.log_file) };
    log_line(&log_path, "INFO", "GPSNTP starting (GPS-only; no system-clock fallback)");
    let clock = Arc::new(Mutex::new(None));
    let mut reader_cfg = cfg.clone();
    reader_cfg.log_file = log_path.clone();
    let reader_clock = Arc::clone(&clock);
    let reader_stop = Arc::clone(&stop);
    thread::spawn(move || gps_reader(reader_cfg, reader_clock, reader_stop));
    let mut server_cfg = cfg;
    server_cfg.log_file = log_path;
    serve_ntp(server_cfg, clock, stop)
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

    fn install_dir() -> PathBuf { PathBuf::from(INSTALL_DIR) }
    fn installed_exe() -> PathBuf { install_dir().join("gpsntp.exe") }
    fn config_file() -> PathBuf { install_dir().join(CONFIG_FILE) }

    fn set_ini_value(path: &Path, section: &str, key: &str, value: &str) -> Result<(), String> {
        let contents = fs::read_to_string(path).map_err(|e| format!("Cannot read configuration: {e}"))?;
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
            found_key = true;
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
        if let Some(port) = com_port {
            if port.trim().is_empty() { return Err("--com-port requires a COM port such as COM3.".into()); }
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
        if source != destination {
            fs::copy(&source, &destination).map_err(|e| format!("Cannot copy GPSNTP to {}: {e}", destination.display()))?;
        }
        if !config_file().exists() {
            fs::write(config_file(), DEFAULT_CONFIG).map_err(|e| format!("Cannot create default configuration: {e}"))?;
        }
        if let Some(port) = com_port { set_ini_value(&config_file(), "serial", "port", port.trim())?; }
        if let Some(port) = udp_port { set_ini_value(&config_file(), "ntp", "port", &port.to_string())?; }
        let bin_path = format!("\"{}\" --service", destination.display());
        run_sc(&["create", SERVICE_NAME, "binPath=", &bin_path, "start=", "auto", "DisplayName=", "GPSNTP - GPS NTP Server"])?;
        run_sc(&["description", SERVICE_NAME, "Provides GPS-disciplined NTP time on the local network. No system-clock fallback."])?;
        run_sc(&["start", SERVICE_NAME])?;
        println!("GPSNTP installed and started successfully.\nExecutable: {}\nConfiguration: {}\nLog file: {}\\gpsntp.log", destination.display(), config_file().display(), INSTALL_DIR);
        if let Some(port) = com_port { println!("GPS COM port: {}", port); }
        if let Some(port) = udp_port { println!("NTP UDP port: {}", port); }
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
            if let Err(e) = run_app(config.clone(), Arc::clone(&worker_stop)) {
                let fallback = config.parent().unwrap_or(Path::new("C:\\ProgramData\\GPSNTP")).join("gpsntp.log");
                log_line(&fallback, "ERROR", &e);
            }
            let _ = worker_tx.send(());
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
    println!("  gpsntp.exe --console       Run interactively for testing");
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
                let config = config_path_from_args();
                let stop = Arc::new(AtomicBool::new(false));
                let signal_stop = Arc::clone(&stop);
                let _ = ctrlc::set_handler(move || signal_stop.store(true, Ordering::Relaxed));
                if let Err(e) = run_app(config, stop) { Err(e) } else { Ok(()) }
            } else if has("--service") || args.is_empty() {
                win_service::dispatch()
            } else { Err("Unknown option. Use --help for usage.".into()) };
        if let Err(e) = action { eprintln!("GPSNTP: {e}"); std::process::exit(1); }
    }
    #[cfg(not(windows))] {
        if has("--console") {
            let config = config_path_from_args();
            let stop = Arc::new(AtomicBool::new(false));
            let signal_stop = Arc::clone(&stop);
            let _ = ctrlc::set_handler(move || signal_stop.store(true, Ordering::Relaxed));
            if let Err(e) = run_app(config, stop) { eprintln!("GPSNTP: {e}"); std::process::exit(1); }
        } else { eprintln!("GPSNTP currently targets Windows. Use --help for usage."); std::process::exit(1); }
    }
}


#[cfg(test)]
mod tests {
    use super::*;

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
}
