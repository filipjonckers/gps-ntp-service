# GPSNTP

[![made-with-rust](https://img.shields.io/badge/Made%20with-Rust-e61d7e.svg)](https://www.python.org/)
[![GitHub license](https://img.shields.io/github/license/filipjonckers/gps-ntp-service)](https://github.com/filipjonckers/gps-ntp-service/blob/master/LICENSE)
[![Maintenance](https://img.shields.io/badge/Maintained%3F-yes-green.svg)](https://GitHub.com/Naereen/StrapDown.js/graphs/commit-activity)
[![GitHub contributors](https://img.shields.io/github/contributors/filipjonckers/gps-ntp-service)](https://github.com/filipjonckers/gps-ntp-service/graphs/contributors)

[![ko-fi](https://ko-fi.com/img/githubbutton_sm.svg)](https://ko-fi.com/T4G02C6TXH)

**A GPS-only NTP server for Windows, written in Rust.** GPSNTP reads UTC time from an NMEA GPS receiver connected over a serial/USB COM port and serves that time to NTP clients on your local network.

- Native Windows service (automatic start at boot)
- No internet connection required
- No Windows system-clock fallback and never changes the Windows clock
- Fails closed: it sends **no NTP response** unless GPS time is valid and fresh
- Configurable NTP UDP port (default: **11123**)
- Simple INI configuration
- Self-installing and self-uninstalling executable
- MIT licensed

> **Accuracy note:** NMEA over USB does not provide the same timing accuracy as a GPS receiver with a hardware PPS output. Stratum 1 describes the GPS reference, not a guarantee of millisecond accuracy. The server advertises a conservative root dispersion to avoid implying precision that a typical USB/NMEA receiver cannot provide.

## Download

Download the latest Windows release:

[Download GPSNTP for Windows](../../releases/latest)

## Quick start

1. Download `gpsntp.exe` from the latest GitHub Release.
2. Connect your GPS receiver and find its COM port (see [How to find the GPS COM port](#how-to-find-the-gps-com-port) below).
3. Open **Windows Terminal as Administrator**.
4. Run the installer and specify the COM port. The UDP port is optional; it defaults to `11123`:

   ```powershell
   .\gpsntp.exe --install --com-port COM5
   ```

   To use a non-default NTP port as well:

   ```powershell
   .\gpsntp.exe --install --com-port COM5 --udp-port 12345
   ```

5. The installer copies the executable to `C:\ProgramData\GPSNTP`, creates `gpsntp.ini` with defaults, applies the supplied options, registers the automatic-start Windows service, and starts it. You can delete the original downloaded executable after installation.
6. Restart the service after changing the configuration:

   ```powershell
   C:\ProgramData\GPSNTP\gpsntp.exe --stop
   C:\ProgramData\GPSNTP\gpsntp.exe --start
   ```

   Alternatively, use `services.msc` to manage the **GPSNTP - GPS NTP Server** service.

The installer copies the running executable to `C:\ProgramData\GPSNTP\gpsntp.exe`, creates the default INI file if it does not already exist, applies any command-line configuration overrides, registers an automatic-start Windows service, and starts it. Existing INI settings are preserved unless explicitly overridden by an install option. You can delete the original downloaded executable after installation.

## Command-line options

Run these commands from an elevated terminal where indicated. The executable can be run from any directory after download; service management targets the installed service.

| Command | Description |
|---|---|
| `gpsntp.exe --help` | Show help |
| `gpsntp.exe --install` | Install with defaults: COM3 and UDP 11123 (Administrator) |
| `gpsntp.exe --install --com-port COM5` | Install and set the GPS receiver's COM port to COM5 |
| `gpsntp.exe --install --com-port COM5 --udp-port 12345` | Install with COM5 and NTP UDP port 12345 |
| `gpsntp.exe --install --udp-port 11123` | Install with the default COM port and explicitly set UDP port 11123 |
| `gpsntp.exe --uninstall` | Stop and remove the service (Administrator); keeps configuration and logs |
| `gpsntp.exe --start` | Start the installed service (Administrator) |
| `gpsntp.exe --stop` | Stop the installed service (Administrator) |
| `gpsntp.exe --status` | Show Windows service status |
| `gpsntp.exe --list-ports` | List the detected serial (COM) ports with their USB descriptions |
| `gpsntp.exe --console` | Run interactively for diagnostics: shows port open/lost events, GPS fix changes and a status line every 10 s; Ctrl+C stops it |
| `gpsntp.exe --console --verbose` | Same, and also prints every raw NMEA sentence and every NTP request |
| `gpsntp.exe --console --config C:\path\gpsntp.ini` | Run interactively with a custom INI file |

Stop the installed service (`gpsntp.exe --stop`) before using `--console`: the service holds the COM port and the NTP UDP port, so a second instance cannot open them.

**Uninstall does not delete user data.** The configuration and log file remain in `C:\ProgramData\GPSNTP` so that reinstalling does not lose settings. Remove that directory manually only if you also want to delete those files.

## How to find the GPS COM port

Windows assigns a COM port number to most USB GPS receivers. You must enter that port in the `[serial]` section of `gpsntp.ini`, or provide it during installation with `--com-port`.

### Method 1: Device Manager (recommended)

1. Connect the GPS USB receiver and wait a few seconds for Windows to detect it.
2. Right-click the Windows **Start** button and select **Device Manager**.
3. Expand **Ports (COM & LPT)**.
4. Look for an entry associated with the receiver. It may be named, for example, `USB-SERIAL CH340 (COM5)`, `u-blox GNSS Receiver (COM7)`, or `USB Serial Device (COM4)`.
5. Note the value in parentheses, such as `COM5`. That is the port to use.
6. If there is no **Ports (COM & LPT)** category, check **Other devices** for an uninstalled driver, or disconnect and reconnect the receiver while watching Device Manager to identify the new entry.

### Method 2: PowerShell

Open a normal PowerShell window and run:

```powershell
Get-CimInstance Win32_SerialPort | Select-Object DeviceID, Name
```

This lists detected serial ports and their COM names. Some USB GPS receivers expose a serial interface that may not appear in this list; for those devices, use Device Manager.

### Install using the detected port

For example, if Device Manager shows `USB-SERIAL CH340 (COM5)`, install GPSNTP with:

```powershell
.\gpsntp.exe --install --com-port COM5
```

The NTP UDP port is optional and defaults to `11123`. To choose another port, add `--udp-port`:

```powershell
.\gpsntp.exe --install --com-port COM5 --udp-port 12345
```

You can also change either value later in `C:\ProgramData\GPSNTP\gpsntp.ini`; restart the service after editing the file.

## Configuration

The installer creates `C:\ProgramData\GPSNTP\gpsntp.ini` with these defaults:

```ini
; GPSNTP configuration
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
```

| Setting | Default | Description |
|---|---:|---|
| `serial.port` | `COM3` | GPS receiver COM port |
| `serial.baud` | `9600` | Serial baud rate |
| `ntp.bind` | `0.0.0.0` | IPv4 address to bind; `0.0.0.0` listens on all interfaces |
| `ntp.port` | `11123` | NTP UDP port |
| `ntp.max_age_seconds` | `3` | Maximum age of the last accepted GPS sentence (1–30 seconds) |
| `logging.level` | `info` | Log file detail: `error`, `warn`, `info` or `debug` (`--console` always shows everything) |
| `logging.file` | `gpsntp.log` | Log filename; relative paths are resolved under the ProgramData directory |

The INI file may be saved as UTF-8 (with or without BOM) or UTF-16, so Notepad and PowerShell edits are read correctly. `serial.port` accepts `COM5` as well as `\\.\COM5`.

After editing the INI file, restart the service. Allow inbound UDP traffic on the configured port in Windows Defender Firewall if clients on other computers need to connect. Example elevated PowerShell command:

```powershell
New-NetFirewallRule -DisplayName "GPSNTP (UDP 11123)" -Direction Inbound -Protocol UDP -LocalPort 11123 -Action Allow
```

Remove that firewall rule when it is no longer needed:

```powershell
Remove-NetFirewallRule -DisplayName "GPSNTP (UDP 11123)"
```

## GPS validity and fail-closed behaviour

GPSNTP currently uses valid NMEA RMC sentences. It verifies the NMEA checksum and requires an active (`A`) RMC status. It also requires consecutive, plausible time samples before it starts serving. A void (`V`) RMC sentence clears the accepted time. If the COM port disconnects, time data becomes stale, or the GPS receiver stops providing valid data, GPSNTP stops answering NTP requests. It does not serve the last known time, Windows time, or internet time as a fallback.

A receiver that reports a date before 2020 (typical for firmware affected by the GPS week-number rollover) is treated as having no valid time, and an RMC sentence whose mode indicator is `N` is treated like a void sentence.

The default freshness limit is three seconds. Choose a value appropriate for the receiver's NMEA update rate. A receiver configured to emit RMC less frequently than once every three seconds will need a larger value.

## NetTime and other NTP clients

Configure the GPSNTP host as an NTP source using its LAN address and configured UDP port (default `11123`), for example `192.168.1.10:11123`. Keep your internet NTP servers as the preferred sources in your client software and use GPSNTP as an additional independent source. Client source selection and failover behaviour depend on the NTP client; verify the behaviour of your chosen client by temporarily disconnecting internet access.

NTP normally uses UDP port 123, but clients that support a custom server port can use GPSNTP's default UDP port 11123. GPSNTP does not occupy port 123 by default, so it can coexist with NetTime serving on UDP 123 on the same PC. If you choose a different GPSNTP port during installation, use that same port in your NTP client and firewall rule.

## Logs and troubleshooting

- Log file: `C:\ProgramData\GPSNTP\gpsntp.log`
- Service status: `C:\ProgramData\GPSNTP\gpsntp.exe --status` or `services.msc`
- Confirm the receiver's COM port and baud rate in Device Manager.
- Run `gpsntp.exe --list-ports` to see which COM port Windows assigned to the receiver. Windows can give the same dongle a different COM number when it is moved to another USB port.
- Stop the service, then run `gpsntp.exe --console` from an elevated terminal. It reports when the serial port opens or cannot be opened (with the reason and the detected ports), when valid NMEA arrives, when the GPS fix is acquired or lost, and when NTP requests are ignored. Typical messages:
  - `Cannot open GPS serial port ... access denied`: another program (PuTTY, the service) holds the port.
  - `Port ... is open but no data has been received`: receiver not sending, wrong port, or the device needs DTR (GPSNTP asserts DTR and RTS automatically).
  - `Receiving data ... but no valid NMEA sentence`: wrong baud rate.
  - `GPS receiver reports no fix yet`: NMEA flows but the receiver has no satellite fix (try a spot with sky view).
- Check Windows Defender Firewall and confirm clients use UDP port `11123`.
- Use [Wireshark](https://www.wireshark.org) with `udp.port == 11123` to inspect NTP traffic.

## Build from source

Requirements: Rust stable toolchain and the Windows MSVC build tools.

```powershell
cargo test
cargo build --release
```

The executable is created at `target\release\gpsntp.exe`.

## GitHub Actions

The workflow in `.github/workflows/build.yml` builds and tests the project on `windows-latest` for pushes, pull requests, tags, and manual runs. Build artifacts are uploaded to the workflow run. Pushing a version tag such as `v0.1.0` also creates a GitHub Release containing `gpsntp.exe`, the README, and the example configuration.

## Security and operational notes

- The service runs under the Windows LocalSystem account by default. This is a common choice for a machine-wide Windows service and allows access to installed COM devices. Restrict physical and network access to the host as appropriate.
- The service listens on all IPv4 interfaces by default. Use Windows Firewall to limit which LAN devices can query it, or set a specific bind address.
- NTP is unauthenticated by design in this small LAN-oriented implementation. Do not expose it directly to the public internet.
- GPSNTP does not set or discipline the host's Windows clock. A tool like [NetTime](https://www.timesynctool.com) can be used to do this, with gpsntp as backup source for internet ntp servers.

## Current limitations

- NMEA RMC over serial/USB only; PPS input is not implemented.
- GPS time accuracy depends on the receiver, NMEA update interval, USB/serial buffering, and host scheduling.
- The current implementation should be validated with the target GPS receiver and NTP clients before operational use.

## License

See [LICENSE](LICENSE).
