//! Linux controls without additional native dependencies. logind/backlight writes
//! and power requests remain subject to the user's session and polkit policy.

use std::{
    fs::{self, OpenOptions},
    path::{Path, PathBuf},
    process::Command,
};

use anyhow::{Context, Result, ensure};

use super::{
    Backends, Brightness, PercentOutput, PercentVolume, Power, Volume,
    ddcutil::{DdcDisplays, DdcTool, DdcWrite, Ddcutil, Retry},
    display_group::{CapturedDisplay, DisplayDriver, DisplayGroup, DisplayWrite, NotAttempted},
    process,
};
use crate::settings::EndAction;

fn command(program: &str, args: &[&str]) -> Result<String> {
    process::run(
        Command::new(program).args(args).env("LC_ALL", "C"),
        process::TIMEOUT,
    )
}

fn parse_wpctl(output: &str) -> Result<f32> {
    let value = output
        .trim()
        .strip_prefix("Volume:")
        .context("missing wpctl Volume field")?
        .split_whitespace()
        .next()
        .context("empty wpctl volume")?;
    let level: f32 = value.parse().context("parsing wpctl volume")?;
    ensure!(level.is_finite() && level >= 0.0, "invalid wpctl volume");
    Ok(level)
}

struct Channel {
    level: f32,
    // The native setting is more precise than the percentage shown by the tool.
    native: Option<u32>,
}

fn average(channels: &[Channel]) -> Result<f32> {
    ensure!(!channels.is_empty(), "no channel volume percentages found");
    Ok(channels.iter().map(|c| c.level.min(1.0)).sum::<f32>() / channels.len() as f32)
}

fn percentage(value: &str) -> Result<f32> {
    let percent: f32 = value.parse().context("parsing audio percentage")?;
    ensure!(
        percent.is_finite() && percent >= 0.0,
        "invalid audio percentage"
    );
    Ok(percent / 100.0)
}

fn parse_pactl(output: &str) -> Result<Vec<Channel>> {
    let mut channels = Vec::new();
    for entry in output.split(',') {
        let before = channels.len();
        let words: Vec<_> = entry.split_whitespace().collect();
        for (index, word) in words.iter().enumerate() {
            let Some(value) = word.strip_suffix('%') else {
                continue;
            };
            let percent = percentage(value)?;
            // pactl prints "native / percent / dB". 65536 is PA_VOLUME_NORM.
            let native = if index >= 2 && words[index - 1] == "/" {
                Some(
                    words[index - 2]
                        .parse::<u32>()
                        .context("parsing PulseAudio volume")?,
                )
            } else {
                None
            };
            channels.push(Channel {
                level: native.map_or(percent, |n| n as f32 / 65536.0),
                native,
            });
        }
        // A single argument sets every channel, including any we failed to parse.
        ensure!(channels.len() > before, "missing PulseAudio channel volume");
    }
    Ok(channels)
}

fn parse_amixer(output: &str) -> Result<Vec<Channel>> {
    let mut channels = Vec::new();
    for line in output.lines() {
        let Some((label, playback)) = line.split_once("Playback") else {
            continue;
        };
        if label.trim() == "Limits:" || playback.trim_start().starts_with("channels:") {
            continue;
        }
        // A shared control can also list Capture on this line.
        let mut words = playback
            .split_whitespace()
            .take_while(|word| *word != "Capture");
        let raw = words
            .next()
            .context("missing ALSA playback volume")?
            .parse::<i64>()
            .context("parsing ALSA playback volume")?;
        let value = words
            .find_map(|word| word.strip_prefix('[')?.strip_suffix("%]"))
            .context("missing ALSA playback percentage")?;
        channels.push(Channel {
            level: percentage(value)?,
            // A negative step looks like an option to amixer. Restore its
            // mapped percentage instead.
            native: u32::try_from(raw).ok(),
        });
    }
    Ok(channels)
}

/// PipeWire can reuse a numeric node ID after a device disconnects.
#[derive(Clone, Debug, PartialEq, Eq)]
struct PipeWireSink {
    id: String,
    serial: u64,
    name: String,
}

impl PipeWireSink {
    fn parse(output: &str) -> Result<Self> {
        let id = output
            .lines()
            .next()
            .and_then(|line| line.strip_prefix("id "))
            .and_then(|line| line.strip_suffix(", type PipeWire:Interface:Node"))
            .context("missing PipeWire node ID")?
            .parse::<u32>()?;
        let property = |key: &str| {
            output
                .lines()
                .find_map(|line| {
                    let (field, value) =
                        line.trim().trim_start_matches('*').trim().split_once('=')?;
                    let value = value.trim().strip_prefix('"')?.strip_suffix('"')?;
                    (field.trim() == key && !value.is_empty()).then_some(value)
                })
                .with_context(|| format!("missing PipeWire {key}"))
        };
        Ok(Self {
            id: id.to_string(),
            serial: property("object.serial")?.parse()?,
            name: property("node.name")?.to_owned(),
        })
    }

    // A device can disappear during suspend and return with a new ID and
    // serial. Keep the restore retryable until its original name returns.
    fn refresh(&mut self, run: &mut impl FnMut(&str, &[&str]) -> Result<String>) -> Result<()> {
        if run("wpctl", &["inspect", &self.id])
            .and_then(|output| Self::parse(&output))
            .is_ok_and(|current| current == *self)
        {
            return Ok(());
        }

        let id = match run("wpctl", &["list", "audio", "sinks"]) {
            Ok(list) => {
                let mut matches = list.lines().filter_map(|line| {
                    let mut fields = line.split('\t');
                    let id = fields.next()?.parse::<u32>().ok()?;
                    (fields.next()? == self.name).then_some(id)
                });
                let id = matches
                    .next()
                    .context("captured PipeWire output unavailable")?;
                ensure!(matches.next().is_none(), "ambiguous PipeWire output name");
                id.to_string()
            }
            // Older wpctl versions lack list. Only accept the default if it
            // is the same named output, never write to the default alias.
            Err(_) => "@DEFAULT_AUDIO_SINK@".to_owned(),
        };
        let current = Self::parse(&run("wpctl", &["inspect", &id])?)?;
        ensure!(
            current.name == self.name,
            "captured PipeWire output changed"
        );
        *self = current;
        Ok(())
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum AudioTool {
    PipeWire(Option<PipeWireSink>),
    PulseAudio(Option<String>),
    Alsa,
}

struct LinuxVolume<F> {
    tool: AudioTool,
    run: F,
    channels: Vec<Channel>,
    #[cfg(any(test, feature = "testing"))]
    pinned: Option<(AudioTool, usize)>,
}

impl<F> LinuxVolume<F> {
    fn new(tool: AudioTool, run: F) -> Self {
        Self {
            tool,
            run,
            channels: Vec::new(),
            #[cfg(any(test, feature = "testing"))]
            pinned: None,
        }
    }

    #[cfg(any(test, feature = "testing"))]
    fn validate_capture(&self) -> Result<()> {
        ensure!(
            !self.channels.is_empty()
                && self.channels.iter().all(|c| (0.0..=1.0).contains(&c.level)),
            "raw volume cannot be restored by the normalized backend; disable amplification before running the hardware test"
        );
        if let Some((tool, count)) = &self.pinned {
            ensure!(
                tool == &self.tool && *count == self.channels.len(),
                "audio output changed during hardware test"
            );
        }
        Ok(())
    }

    // The engine fades the average. Scale every channel by the same factor
    // and restore native steps only at the exact captured level. A quiet
    // channel can round to 0% without actually being silent.
    fn channel_args_for(
        channels: &[Channel],
        percent: u8,
        level: f32,
        pulse: bool,
    ) -> Result<Vec<String>> {
        let original = average(channels)?;
        let at_original = level == original;
        let scale = if at_original || original == 0.0 {
            1.0
        } else {
            (f32::from(percent) / (100.0 * original)).min(1.0)
        };
        Ok(channels
            .iter()
            .map(|channel| {
                if let Some(raw) = channel.native {
                    if pulse {
                        return ((raw.min(65536) as f32 * scale).round() as u32).to_string();
                    }
                    if at_original {
                        return raw.to_string();
                    }
                }
                format!(
                    "{}%",
                    (channel.level.min(1.0) * scale * 100.0).round() as u8
                )
            })
            .collect())
    }
}

impl<F: FnMut(&str, &[&str]) -> Result<String> + Send> PercentOutput for LinuxVolume<F> {
    fn get(&mut self) -> Result<f32> {
        let Self { tool, run, .. } = self;
        self.channels.clear();
        self.channels = match tool {
            AudioTool::PipeWire(captured) => {
                *captured = None;
                let sink =
                    PipeWireSink::parse(&run("wpctl", &["inspect", "@DEFAULT_AUDIO_SINK@"])?)?;
                let level = parse_wpctl(&run("wpctl", &["get-volume", &sink.id])?)?;
                *captured = Some(sink);
                vec![Channel {
                    level,
                    native: None,
                }]
            }
            AudioTool::PulseAudio(captured) => {
                *captured = None;
                let output = run("pactl", &["get-default-sink"])?;
                let name = output.trim();
                // A numeric index can be reused and a symbolic default can move.
                ensure!(
                    !name.is_empty()
                        && !name.starts_with(['-', '@'])
                        && !name.chars().all(|c| c.is_ascii_digit())
                        && !name.contains(char::is_whitespace),
                    "invalid PulseAudio sink name"
                );
                let level = parse_pactl(&run("pactl", &["get-sink-volume", name])?)?;
                *captured = Some(name.to_owned());
                level
            }
            AudioTool::Alsa => parse_amixer(&run("amixer", &["-M", "get", "Master"])?)?,
        };
        #[cfg(any(test, feature = "testing"))]
        if self.pinned.is_some()
            && let Err(error) = self.validate_capture()
        {
            self.channels.clear();
            return Err(error);
        }
        average(&self.channels)
    }

    fn write_percent(&mut self, percent: u8, level: f32) -> Result<()> {
        ensure!(
            !self.channels.is_empty(),
            "volume must be captured before writing"
        );
        match &mut self.tool {
            AudioTool::PipeWire(Some(sink)) => {
                // Only inspect on actual writes, after the unchanged-percent skip.
                sink.refresh(&mut self.run)?;
                #[cfg(any(test, feature = "testing"))]
                if let Some((AudioTool::PipeWire(Some(expected)), _)) = &self.pinned {
                    ensure!(
                        expected == sink,
                        "PipeWire output changed during hardware test"
                    );
                }
                (self.run)(
                    "wpctl",
                    &[
                        "set-volume",
                        &sink.id,
                        &format!("{}", f32::from(percent) / 100.0),
                    ],
                )?;
            }
            AudioTool::PulseAudio(Some(name)) => {
                let mut args = vec!["set-sink-volume", name.as_str()];
                let channels = Self::channel_args_for(&self.channels, percent, level, true)?;
                args.extend(channels.iter().map(String::as_str));
                (self.run)("pactl", &args)?;
            }
            AudioTool::Alsa => {
                let channels = Self::channel_args_for(&self.channels, percent, level, false)?;
                (self.run)(
                    "amixer",
                    &["-M", "set", "Master", "playback", &channels.join(",")],
                )?;
            }
            _ => anyhow::bail!("volume must be captured before writing"),
        }
        Ok(())
    }
}

fn read_number(path: &Path) -> Result<u32> {
    fs::read_to_string(path)
        .with_context(|| format!("reading {}", path.display()))?
        .trim()
        .parse()
        .with_context(|| format!("parsing {}", path.display()))
}

fn normalized_backlight(value: u32, max: u32) -> Result<f32> {
    ensure!(
        max != 0 && value <= max,
        "invalid backlight value {value}/{max}"
    );
    Ok(value as f32 / max as f32)
}

#[derive(Clone, Copy)]
enum BacklightWriter {
    Sysfs,
    Logind,
    Brightnessctl,
}

struct Backlight {
    path: PathBuf,
    name: String,
    writer: BacklightWriter,
}

impl Backlight {
    /// The current level, and the native maximum it is measured against.
    fn read(&self) -> Result<(f32, u32)> {
        let max = read_number(&self.path.join("max_brightness"))?;
        let level = normalized_backlight(read_number(&self.path.join("brightness"))?, max)?;
        Ok((level, max))
    }

    fn set(&self, value: u32) -> Result<()> {
        let value = value.to_string();
        match self.writer {
            BacklightWriter::Sysfs => fs::write(self.path.join("brightness"), value)
                .with_context(|| format!("writing {} brightness", self.name))?,
            BacklightWriter::Logind => {
                if let Err(error) = command(
                    "busctl",
                    &[
                        "--system",
                        "--timeout=3",
                        "--allow-interactive-authorization=no",
                        "call",
                        "org.freedesktop.login1",
                        "/org/freedesktop/login1/session/auto",
                        "org.freedesktop.login1.Session",
                        "SetBrightness",
                        "ssu",
                        "backlight",
                        &self.name,
                        &value,
                    ],
                ) {
                    command("brightnessctl", &["--device", &self.name, "set", &value])
                        .with_context(|| {
                            format!("logind brightness failed: {error:#}; brightnessctl fallback")
                        })?;
                }
            }
            BacklightWriter::Brightnessctl => {
                command("brightnessctl", &["--device", &self.name, "set", &value])?;
            }
        }
        Ok(())
    }
}

impl Backlight {
    /// The backlights Nightcap can write now; an error when there are none.
    fn discover() -> Result<Vec<Self>> {
        let mut paths: Vec<_> = fs::read_dir("/sys/class/backlight")
            .context("enumerating backlights")?
            .filter_map(|entry| entry.ok().map(|entry| entry.path()))
            .collect();
        paths.sort();
        let logind_available = command(
            "busctl",
            &[
                "--system",
                "--timeout=3",
                "introspect",
                "org.freedesktop.login1",
                "/org/freedesktop/login1/session/auto",
                "org.freedesktop.login1.Session",
            ],
        )
        .is_ok_and(|output| output.contains("SetBrightness"));
        let mut devices = Vec::new();
        for path in paths {
            let Some(name) = path
                .file_name()
                .and_then(|value| value.to_str())
                .map(str::to_owned)
            else {
                continue;
            };
            // Opening without truncation/writing checks access without changing brightness.
            let writer = if OpenOptions::new()
                .write(true)
                .open(path.join("brightness"))
                .is_ok()
            {
                BacklightWriter::Sysfs
            } else if logind_available {
                BacklightWriter::Logind
            } else if command("brightnessctl", &["--device", &name, "info"]).is_ok() {
                // brightnessctl can have udev/setuid access even when sysfs is read-only.
                BacklightWriter::Brightnessctl
            } else {
                continue;
            };
            let device = Backlight { path, name, writer };
            if device.read().is_ok() {
                devices.push(device);
            }
        }
        ensure!(
            !devices.is_empty(),
            "no usable backlight control (sysfs/logind/brightnessctl)"
        );
        Ok(devices)
    }
}

/// A captured display: a backlight by its index, or a DDC/CI display by its I2C bus.
#[derive(Clone, Copy, Debug, PartialEq)]
enum DisplayKey {
    Backlight(usize),
    Ddc(u32),
}

/// Backlights and external DDC/CI displays, faded as one display group. A machine
/// with only backlights reads and writes exactly as before DDC/CI was added.
struct LinuxDisplays<T: DdcTool = Ddcutil> {
    backlights: Vec<Backlight>,
    ddc: Option<DdcDisplays<T>>,
    #[cfg(any(test, feature = "testing"))]
    pinned: Option<Vec<(u32, super::ddcutil::MonitorId)>>,
}

impl<T: DdcTool + Send> DisplayDriver for LinuxDisplays<T> {
    type Key = DisplayKey;

    fn capture(&mut self) -> Result<Vec<CapturedDisplay<DisplayKey>>> {
        let mut failure = None;
        let mut displays: Vec<_> = self
            .backlights
            .iter()
            .enumerate()
            .filter_map(|(key, device)| match device.read() {
                Ok((level, max)) => Some(CapturedDisplay {
                    key: DisplayKey::Backlight(key),
                    level,
                    min: 0,
                    max,
                }),
                Err(error) => {
                    log::warn!("Skipping backlight {}: {error:#}", device.name);
                    failure = Some(error);
                    None
                }
            })
            .collect();
        #[cfg(any(test, feature = "testing"))]
        if self.pinned.is_some() {
            ensure!(
                displays.len() == self.backlights.len(),
                "backlight unavailable during hardware test"
            );
        }
        if let Some(ddc) = self.ddc.as_mut() {
            let (captured, ddc_failure) = ddc.capture();
            #[cfg(any(test, feature = "testing"))]
            if let Some(expected) = &self.pinned {
                ensure!(
                    *expected == ddc.identities(),
                    "DDC displays changed during hardware test"
                );
            }
            displays.extend(captured.into_iter().map(|display| CapturedDisplay {
                key: DisplayKey::Ddc(display.key),
                level: display.level,
                min: display.min,
                max: display.max,
            }));
            failure = ddc_failure.or(failure);
        }
        match failure {
            Some(error) if displays.is_empty() => Err(error),
            _ => Ok(displays),
        }
    }

    fn write(&mut self, writes: &[DisplayWrite<DisplayKey>]) -> Vec<Result<()>> {
        let ddc_writes: Vec<_> = writes
            .iter()
            .filter_map(|write| match write.key {
                DisplayKey::Ddc(bus) => Some(DdcWrite {
                    key: bus,
                    value: write.value,
                    restoring: write.restoring,
                }),
                DisplayKey::Backlight(_) => None,
            })
            .collect();
        let mut ddc_results = self
            .ddc
            .as_ref()
            .map_or_else(Vec::new, |ddc| ddc.write(&ddc_writes))
            .into_iter();
        writes
            .iter()
            .map(|write| match write.key {
                DisplayKey::Backlight(index) => self.backlights[index].set(write.value),
                DisplayKey::Ddc(_) => ddc_results.next().unwrap_or_else(|| {
                    Err(NotAttempted("the DDC/CI write was not attempted".into()).into())
                }),
            })
            .collect()
    }
}

struct LinuxPower;

fn hibernate_supported() -> bool {
    match command(
        "busctl",
        &[
            "--system",
            "--timeout=5",
            "--allow-interactive-authorization=no",
            "call",
            "org.freedesktop.login1",
            "/org/freedesktop/login1",
            "org.freedesktop.login1.Manager",
            "CanHibernate",
        ],
    ) {
        Ok(output) => logind_allows_hibernate(&output),
        Err(error) => {
            log::debug!("Hibernate capability check failed: {error:#}");
            false
        }
    }
}

fn logind_allows_hibernate(output: &str) -> bool {
    // "challenge" requires authentication and cannot be used unattended by the timer.
    output.trim() == "s \"yes\""
}

impl Power for LinuxPower {
    fn perform(&mut self, action: EndAction) -> Result<()> {
        // The exit status is the answer: a request that succeeded counts as accepted
        // whatever it printed.
        send_power_request(
            action,
            Path::new("/run/systemd/system").exists(),
            |program, args| {
                process::succeeds(
                    Command::new(program).args(args).env("LC_ALL", "C"),
                    process::POWER_TIMEOUT,
                )
            },
        )
    }
}

/// Sends the single request `power_request` chooses; its failure is final.
fn send_power_request(
    action: EndAction,
    systemd_booted: bool,
    send: impl FnOnce(&str, &[&str]) -> Result<()>,
) -> Result<()> {
    let (program, args) = power_request(action, systemd_booted);
    send(program, &args).with_context(|| format!("requesting {action:?} with {program}"))
}

/// The one request for `action`, chosen before anything is sent. A request that
/// failed may still have been accepted (a D-Bus reply can time out while logind
/// suspends), so none is ever followed by another: that could put the machine to
/// sleep again just after it wakes. Older systemctl versions retry a timed-out
/// logind call by starting the sleep target themselves, so systemd hosts call
/// logind directly. Hosts without systemd as init (elogind) use its loginctl,
/// which has these verbs. Neither may stop to ask for a password: an unattended
/// timer cannot answer one, and it would hold the request until morning.
fn power_request(action: EndAction, systemd_booted: bool) -> (&'static str, Vec<&'static str>) {
    let (verb, method) = match action {
        EndAction::Sleep => ("suspend", "Suspend"),
        EndAction::Hibernate => ("hibernate", "Hibernate"),
        EndAction::Shutdown => ("poweroff", "PowerOff"),
    };
    if systemd_booted {
        (
            "busctl",
            vec![
                "--system",
                "--timeout=10",
                "--allow-interactive-authorization=no",
                "call",
                "org.freedesktop.login1",
                "/org/freedesktop/login1",
                "org.freedesktop.login1.Manager",
                method,
                "b",
                "false",
            ],
        )
    } else {
        ("loginctl", vec!["--no-ask-password", verb])
    }
}

/// Backlights and DDC/CI displays found now, or `None` when there are neither.
fn displays() -> Option<LinuxDisplays> {
    let backlights = Backlight::discover().unwrap_or_else(|error| {
        log::debug!("Linux backlight brightness unavailable: {error:#}");
        Vec::new()
    });
    let ddc = DdcDisplays::discover(Ddcutil, Retry::DEFAULT)
        .inspect_err(|error| log::debug!("DDC/CI brightness unavailable: {error:#}"))
        .ok();
    (!backlights.is_empty() || ddc.is_some()).then_some(LinuxDisplays {
        backlights,
        ddc,
        #[cfg(any(test, feature = "testing"))]
        pinned: None,
    })
}

fn discover_volume<F: FnMut(&str, &[&str]) -> Result<String> + Copy + Send>(
    run: F,
) -> Option<LinuxVolume<F>> {
    for (tool_name, tool) in [
        ("PipeWire", AudioTool::PipeWire(None)),
        ("PulseAudio", AudioTool::PulseAudio(None)),
        ("ALSA", AudioTool::Alsa),
    ] {
        let mut backend = LinuxVolume::new(tool, run);
        match backend.get() {
            Ok(_) => return Some(backend),
            Err(error) => log::debug!("{tool_name} volume unavailable: {error:#}"),
        }
    }
    None
}

fn assemble(
    displays: Option<LinuxDisplays>,
    volume: Option<impl PercentOutput + 'static>,
) -> Backends {
    let brightness =
        displays.map(|displays| Box::new(DisplayGroup::new(displays)) as Box<dyn Brightness>);
    Backends {
        brightness,
        volume: volume.map(|backend| Box::new(PercentVolume::new(backend)) as Box<dyn Volume>),
        power: Box::new(LinuxPower),
        hibernate_supported: hibernate_supported(),
    }
}

pub fn backends() -> Backends {
    assemble(displays(), discover_volume(command))
}

/// QA checks the very output the app selected before any cleanup guard can
/// write a clamped level, then pins later captures to that same device.
#[cfg(any(test, feature = "testing"))]
pub fn checked_runtime_backends() -> Result<(Backends, impl Eq, f32)> {
    let mut displays = displays();
    let screens = displays.as_mut().map(|group| {
        let backlights = group
            .backlights
            .iter()
            .map(|b| b.path.clone())
            .collect::<Vec<_>>();
        let monitors = group
            .ddc
            .as_ref()
            .map(DdcDisplays::identities)
            .unwrap_or_default();
        group.pinned = Some(monitors.clone());
        (backlights, monitors)
    });
    let mut volume = discover_volume(command);
    let mut tolerance = 0.015;
    let identity = if let Some(backend) = &mut volume {
        backend.validate_capture()?;
        if backend.tool == AudioTool::Alsa {
            tolerance = 0.05;
        }
        backend.pinned = Some((backend.tool.clone(), backend.channels.len()));
        backend.pinned.clone()
    } else {
        None
    };
    Ok((assemble(displays, volume), (screens, identity), tolerance))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::platform::{
        Partial,
        ddcutil::tests::{FakeDdc, FakeDisplay, QUICK},
    };
    use anyhow::bail;

    #[test]
    fn each_end_action_is_one_unattended_request_to_the_hosts_login_manager() {
        for (action, verb, method) in [
            (EndAction::Sleep, "suspend", "Suspend"),
            (EndAction::Hibernate, "hibernate", "Hibernate"),
            (EndAction::Shutdown, "poweroff", "PowerOff"),
        ] {
            let (program, args) = power_request(action, true);
            assert_eq!(program, "busctl");
            assert!(args.contains(&"--allow-interactive-authorization=no"));
            assert_eq!(args[args.len() - 3..], [method, "b", "false"]);
            let (program, args) = power_request(action, false);
            assert_eq!(
                (program, args),
                ("loginctl", vec!["--no-ask-password", verb])
            );
        }
    }

    #[test]
    fn a_failed_power_request_is_never_followed_by_another() {
        for systemd_booted in [true, false] {
            let mut sent = Vec::new();
            let error = send_power_request(EndAction::Sleep, systemd_booted, |program, _| {
                sent.push(program.to_owned());
                bail!("Call failed: Connection timed out")
            })
            .unwrap_err();
            assert_eq!(sent.len(), 1, "{sent:?}");
            assert!(format!("{error:#}").contains("timed out"), "{error:#}");
        }
    }

    #[test]
    fn hibernate_requires_logind_to_allow_it_without_authentication() {
        assert!(logind_allows_hibernate("s \"yes\"\n"));
        for output in [
            "s \"no\"",
            "s \"na\"",
            "s \"challenge\"",
            "s \"inhibited\"",
            "s \"inhibitor-blocked\"",
            "s \"challenge-inhibitor-blocked\"",
            "",
            "yes",
            "b true",
            "s \"yes\" garbage",
        ] {
            assert!(!logind_allows_hibernate(output), "{output:?}");
        }
    }

    fn backlight_devices(dir: &Path, levels: &[(&str, u32)]) -> Vec<Backlight> {
        let mut devices = Vec::new();
        for (name, level) in levels {
            let path = dir.join(name);
            fs::create_dir(&path).unwrap();
            fs::write(path.join("brightness"), level.to_string()).unwrap();
            fs::write(path.join("max_brightness"), "100").unwrap();
            devices.push(Backlight {
                path,
                name: (*name).into(),
                writer: BacklightWriter::Sysfs,
            });
        }
        devices
    }

    fn backlights(dir: &Path, levels: &[(&str, u32)]) -> DisplayGroup<LinuxDisplays> {
        DisplayGroup::new(LinuxDisplays {
            backlights: backlight_devices(dir, levels),
            ddc: None,
            pinned: None,
        })
    }

    fn value(dir: &Path, name: &str) -> u32 {
        read_number(&dir.join(name).join("brightness")).unwrap()
    }

    fn break_writes(dir: &Path, name: &str) {
        let brightness = dir.join(name).join("brightness");
        fs::remove_file(&brightness).unwrap();
        fs::create_dir(&brightness).unwrap();
    }

    #[test]
    fn backlight_baselines_refresh_only_on_get_and_restore_each_device() {
        let dir = tempfile::tempdir().unwrap();
        let dir = dir.path();
        let mut backend = backlights(dir, &[("dim", 20), ("bright", 80)]);
        assert_eq!(backend.get().unwrap(), 0.8);
        backend.set(0.4).unwrap();
        assert_eq!((value(dir, "dim"), value(dir, "bright")), (10, 40));
        backend.set(0.8).unwrap();
        assert_eq!((value(dir, "dim"), value(dir, "bright")), (20, 80));
        backend.set(0.4).unwrap();
        assert_eq!(backend.get().unwrap(), 0.4);
        backend.set(0.2).unwrap();
        assert_eq!((value(dir, "dim"), value(dir, "bright")), (5, 20));
    }

    #[test]
    fn a_failed_backlight_does_not_block_fading_or_restoring_the_others() {
        let dir = tempfile::tempdir().unwrap();
        let dir = dir.path();
        let mut backend = backlights(dir, &[("broken", 80), ("healthy", 80)]);
        assert_eq!(backend.get().unwrap(), 0.8);
        backend.set(0.4).unwrap();
        break_writes(dir, "broken");
        assert!(backend.set(0.2).unwrap_err().is::<Partial>());
        assert_eq!(value(dir, "healthy"), 20);
        assert!(backend.restore(0.8).unwrap_err().is::<Partial>());
        assert_eq!(value(dir, "healthy"), 80);
    }

    #[test]
    fn an_unreadable_backlight_is_left_out_of_the_fade() {
        let dir = tempfile::tempdir().unwrap();
        let dir = dir.path();
        let mut backend = backlights(dir, &[("unreadable", 90), ("healthy", 60)]);
        fs::remove_file(dir.join("unreadable/brightness")).unwrap();
        assert_eq!(backend.get().unwrap(), 0.6);
        backend.set(0.3).unwrap();
        assert_eq!(value(dir, "healthy"), 30);
    }

    fn mixed(
        backlights: Vec<Backlight>,
        ddc: &[(u32, FakeDisplay)],
    ) -> (DisplayGroup<LinuxDisplays<FakeDdc>>, FakeDdc) {
        let tool = FakeDdc::with(ddc);
        let displays = LinuxDisplays {
            backlights,
            ddc: Some(DdcDisplays::discover(tool.clone(), QUICK).unwrap()),
            pinned: None,
        };
        (DisplayGroup::new(displays), tool)
    }

    #[test]
    fn backlights_and_ddc_displays_fade_and_restore_together() {
        let dir = tempfile::tempdir().unwrap();
        let dir = dir.path();
        let (mut group, tool) = mixed(
            backlight_devices(dir, &[("panel", 60)]),
            &[
                (9, FakeDisplay::new(100, 100)),
                (13, FakeDisplay::new(63, 100)),
            ],
        );
        assert_eq!(group.get().unwrap(), 1.0);
        group.set(0.5).unwrap();
        assert_eq!(value(dir, "panel"), 30);
        assert_eq!(tool.writes(), [(9, 50), (13, 31)]);
        group.restore(1.0).unwrap();
        assert_eq!(value(dir, "panel"), 60);
        assert_eq!(tool.writes(), [(9, 100), (13, 63)]);
        assert_eq!((tool.display(9).value, tool.display(13).value), (100, 63));
    }

    #[test]
    fn a_ddc_display_is_written_only_when_its_value_changes() {
        let (mut group, tool) = mixed(Vec::new(), &[(13, FakeDisplay::new(63, 100))]);
        let original = group.get().unwrap();
        // The engine sets a new level every tick; a long fade has thousands.
        let steps = 10_000;
        for step in 1..=steps {
            let level = original - (original - 0.06) * step as f32 / steps as f32;
            group.set(level).unwrap();
        }
        // The first step writes the original value, then each value once on the way down.
        let writes = tool.writes();
        assert_eq!(writes.len(), 58, "{writes:?}");
        assert_eq!(writes.first(), Some(&(13, 63)));
        assert!(writes.windows(2).all(|pair| pair[1].1 == pair[0].1 - 1));
        assert_eq!(writes.last(), Some(&(13, 6)));
    }

    #[test]
    fn ddc_fade_steps_skip_the_read_back_that_restores_make() {
        let (mut group, tool) = mixed(Vec::new(), &[(9, FakeDisplay::new(80, 100))]);
        group.get().unwrap();
        let reads = tool.bench().reads;
        group.set(0.4).unwrap();
        group.set(0.2).unwrap();
        assert_eq!(tool.writes(), [(9, 40), (9, 20)]);
        assert_eq!(tool.bench().reads, reads);
        group.restore(0.8).unwrap();
        assert_eq!(tool.writes(), [(9, 80)]);
        assert_eq!(tool.bench().reads, reads + 1);
    }

    #[test]
    fn dropped_ddc_requests_are_tried_again_within_the_step() {
        let (mut group, tool) = mixed(Vec::new(), &[(9, FakeDisplay::new(80, 100))]);
        group.get().unwrap();
        tool.bench().displays.get_mut(&9).unwrap().dropped = 3;
        group.set(0.4).unwrap();
        assert_eq!(tool.display(9).value, 40);
        // A restore reads back too, through dropped requests.
        tool.bench().displays.get_mut(&9).unwrap().dropped = 3;
        group.restore(0.8).unwrap();
        assert_eq!(tool.display(9).value, 80);
    }

    #[test]
    fn a_ddc_display_that_stops_answering_sits_out_until_the_restore() {
        let dir = tempfile::tempdir().unwrap();
        let dir = dir.path();
        let (mut group, tool) = mixed(
            backlight_devices(dir, &[("panel", 80)]),
            &[(9, FakeDisplay::new(80, 100))],
        );
        group.get().unwrap();
        group.set(0.6).unwrap();
        tool.writes();
        tool.bench().displays.get_mut(&9).unwrap().silent = true;
        let error = group.set(0.4).unwrap_err();
        assert!(error.is::<Partial>(), "{error:#}");
        assert!(format!("{error:#}").contains("Model 9"), "{error:#}");
        assert_eq!(value(dir, "panel"), 40);
        // The silent display is not asked again for the rest of the fade.
        tool.bench().displays.get_mut(&9).unwrap().silent = false;
        group.set(0.2).unwrap();
        assert!(tool.writes().is_empty());
        assert_eq!(value(dir, "panel"), 20);
        // The restore tries it again.
        group.restore(0.8).unwrap();
        assert_eq!(tool.display(9).value, 80);
        assert_eq!(value(dir, "panel"), 80);
    }

    #[test]
    fn a_ddc_restore_the_display_ignored_is_retried() {
        let (mut group, tool) = mixed(Vec::new(), &[(9, FakeDisplay::new(80, 100))]);
        group.get().unwrap();
        group.set(0.4).unwrap();
        tool.bench().displays.get_mut(&9).unwrap().ignores_writes = true;
        assert!(group.restore(0.8).is_err());
        assert_eq!(tool.display(9).value, 40);
        tool.bench().displays.get_mut(&9).unwrap().ignores_writes = false;
        group.restore(0.8).unwrap();
        assert_eq!(tool.display(9).value, 80);
    }

    #[test]
    fn only_ddc_displays_failing_is_a_total_failure() {
        let (mut group, tool) = mixed(Vec::new(), &[(9, FakeDisplay::new(80, 100))]);
        group.get().unwrap();
        tool.bench().displays.get_mut(&9).unwrap().silent = true;
        assert!(!group.set(0.4).unwrap_err().is::<Partial>());
    }

    #[test]
    fn ddc_displays_connected_later_join_the_next_capture() {
        let (mut group, tool) = mixed(Vec::new(), &[(9, FakeDisplay::new(80, 100))]);
        assert_eq!(group.get().unwrap(), 0.8);
        let joined = FakeDdc::with(&[
            (9, FakeDisplay::new(80, 100)),
            (13, FakeDisplay::new(90, 100)),
        ]);
        {
            let detect = joined.bench().detect.clone();
            let mut bench = tool.bench();
            bench.detect = detect;
            bench.displays.insert(13, FakeDisplay::new(90, 100));
        }
        assert_eq!(group.get().unwrap(), 0.9);
        group.set(0.45).unwrap();
        assert_eq!(tool.writes(), [(9, 40), (13, 45)]);
    }

    #[test]
    fn an_unreadable_ddc_display_is_left_out_of_the_fade() {
        let dir = tempfile::tempdir().unwrap();
        let dir = dir.path();
        let (mut group, tool) = mixed(
            backlight_devices(dir, &[("panel", 60)]),
            &[(9, FakeDisplay::new(80, 100))],
        );
        tool.bench().displays.get_mut(&9).unwrap().silent = true;
        assert_eq!(group.get().unwrap(), 0.6);
        group.set(0.3).unwrap();
        assert_eq!(value(dir, "panel"), 30);
        assert!(tool.writes().is_empty());
        // With nothing else to read, the failure explains why.
        let (mut group, tool) = mixed(Vec::new(), &[(9, FakeDisplay::new(80, 100))]);
        tool.bench().displays.get_mut(&9).unwrap().silent = true;
        let error = format!("{:#}", group.get().unwrap_err());
        assert!(error.contains("i2c-9"), "{error}");
    }

    /// Writes each display's captured value back, even if the test fails.
    #[cfg(target_os = "linux")]
    struct RestoreDdc {
        displays: DdcDisplays<Ddcutil>,
        originals: Vec<(u32, u32)>,
    }

    #[cfg(target_os = "linux")]
    impl Drop for RestoreDdc {
        fn drop(&mut self) {
            let writes: Vec<_> = self
                .originals
                .iter()
                .map(|&(bus, value)| DdcWrite {
                    key: bus,
                    value,
                    restoring: true,
                })
                .collect();
            for result in self.displays.write(&writes) {
                if let Err(error) = result {
                    eprintln!("Could not restore a DDC/CI display: {error:#}");
                }
            }
        }
    }

    #[cfg(target_os = "linux")]
    #[test]
    #[ignore = "changes real external display brightness over DDC/CI; run alone"]
    fn native_ddc_displays_fade_and_return_to_their_original_level() -> Result<()> {
        let mut probe = DdcDisplays::discover(Ddcutil, Retry::DEFAULT)?;
        let (captured, _) = probe.capture();
        let native = |display: &CapturedDisplay<u32>| {
            (
                display.key,
                (display.level * display.max as f32).round() as u32,
            )
        };
        let originals: Vec<_> = captured.iter().map(native).collect();
        println!("DDC/CI originals (bus, value): {originals:?}");
        ensure!(
            originals.iter().any(|&(_, value)| value > 0),
            "requires a DDC/CI display above zero"
        );
        let identities = probe.identities();
        let _guard = RestoreDdc {
            displays: probe,
            originals: originals.clone(),
        };
        let mut probe = DdcDisplays::discover(Ddcutil, Retry::DEFAULT)?;
        let mut group = DisplayGroup::new(LinuxDisplays {
            backlights: Vec::new(),
            ddc: Some(DdcDisplays::discover(Ddcutil, Retry::DEFAULT)?),
            pinned: Some(identities),
        });
        let reference = group.get()?;
        let started = std::time::Instant::now();
        let steps = 20;
        for step in 1..=steps {
            group.set(reference * (1.0 - 0.5 * step as f32 / steps as f32))?;
        }
        println!("{steps} fade steps took {:?}", started.elapsed());
        let (halved, _) = probe.capture();
        let halved: Vec<_> = halved.iter().map(native).collect();
        let read = |values: &[(u32, u32)], bus: u32| {
            values
                .iter()
                .find(|(key, _)| *key == bus)
                .map(|&(_, value)| value)
        };
        for (display, &(bus, original)) in captured.iter().zip(&originals) {
            let Some(value) = read(&halved, bus) else {
                bail!("i2c-{bus} could not be read after fading");
            };
            ensure!(
                value.abs_diff(original / 2) <= 1 + display.max / 100,
                "i2c-{bus} reads {value} after fading {original} by half"
            );
        }
        let started = std::time::Instant::now();
        group.restore(reference)?;
        println!("The restore took {:?}", started.elapsed());
        let (restored, _) = probe.capture();
        let restored: Vec<_> = restored.iter().map(native).collect();
        for (display, &(bus, original)) in captured.iter().zip(&originals) {
            let Some(value) = read(&restored, bus) else {
                bail!("i2c-{bus} could not be read after restoring {original}");
            };
            // The tolerance the driver's own restore accepts.
            ensure!(
                value.abs_diff(original) <= (display.max / 100).max(1),
                "i2c-{bus} reads {value} after restoring {original}"
            );
        }
        Ok(())
    }

    #[test]
    fn pipewire_fades_and_restores_the_captured_output_then_recaptures() {
        let first = "id 70, type PipeWire:Interface:Node\n  * object.serial = \"75\"\n  * node.name = \"speaker\"";
        let second = "id 81, type PipeWire:Interface:Node\n    object.serial = \"90\"\n    node.name = \"phones\"";
        let mut calls = [
            ("inspect @DEFAULT_AUDIO_SINK@", first),
            ("get-volume 70", "Volume: 0.72"),
            ("inspect 70", first),
            ("set-volume 70 0.45", ""),
            ("inspect 70", first),
            ("set-volume 70 0.72", ""),
            ("inspect @DEFAULT_AUDIO_SINK@", second),
            ("get-volume 81", "Volume: 0.19"),
            ("inspect 81", second),
            ("set-volume 81 0.1", ""),
        ]
        .into_iter();
        let mut volume = PercentVolume::new(LinuxVolume::new(
            AudioTool::PipeWire(None),
            |program: &str, args: &[&str]| {
                assert_eq!(program, "wpctl");
                let (expected, reply) = calls.next().unwrap();
                assert_eq!(args.join(" "), expected);
                Ok(reply.to_owned())
            },
        ));
        let original = volume.get().unwrap();
        volume.set(0.45).unwrap();
        volume.set(0.451).unwrap();
        volume.restore(original).unwrap();
        assert_eq!(volume.get().unwrap(), 0.19);
        volume.set(0.1).unwrap();
        assert!(calls.next().is_none());
    }

    #[test]
    fn pipewire_waits_for_the_captured_name_and_recovers_its_new_id() {
        let first = "id 70, type PipeWire:Interface:Node\n  * object.serial = \"75\"\n  * node.name = \"speaker\"";
        let other = first.replace("speaker", "phones");
        let returned = first.replace("70", "82").replace("75", "100");
        let mut calls = [
            ("inspect @DEFAULT_AUDIO_SINK@", Some(first)),
            ("get-volume 70", Some("Volume: 0.72")),
            ("inspect 70", Some(other.as_str())),
            ("list audio sinks", Some("70\tphones\taudio/sink\t*")),
            ("inspect 70", None),
            (
                "list audio sinks",
                Some("70\tphones\taudio/sink\t*\n82\tspeaker\taudio/sink\t "),
            ),
            ("inspect 82", Some(returned.as_str())),
            ("set-volume 82 0.72", Some("")),
        ]
        .into_iter();
        let mut volume = PercentVolume::new(LinuxVolume::new(
            AudioTool::PipeWire(None),
            |_: &str, args: &[&str]| {
                let (expected, reply) = calls.next().unwrap();
                assert_eq!(args.join(" "), expected);
                reply.map(str::to_owned).context("no such object")
            },
        ));
        let original = volume.get().unwrap();
        let error = volume.restore(original).unwrap_err();
        assert!(!error.is::<crate::platform::Disconnected>());
        volume.restore(original).unwrap();
        assert!(calls.next().is_none());
    }

    #[test]
    fn older_wpctl_only_rebinds_to_a_verified_default_with_the_same_name() {
        let first = "id 70, type PipeWire:Interface:Node\n  * object.serial = \"75\"\n  * node.name = \"speaker\"";
        let mut defaults = [
            first.to_owned(),
            first.replace("speaker", "phones"),
            "id 70".into(),
            first.replace("75", "90"),
        ]
        .into_iter();
        let mut writes = Vec::new();
        let mut volume = PercentVolume::new(LinuxVolume::new(
            AudioTool::PipeWire(None),
            |_: &str, args: &[&str]| match args {
                ["inspect", "@DEFAULT_AUDIO_SINK@"] => Ok(defaults.next().unwrap()),
                ["get-volume", "70"] => Ok("Volume: 0.72".into()),
                ["inspect", "70"] => bail!("object gone"),
                ["list", ..] => bail!("unknown command"),
                ["set-volume", id, level] => {
                    writes.push(format!("{id} {level}"));
                    Ok(String::new())
                }
                _ => panic!("unexpected command {args:?}"),
            },
        ));
        let original = volume.get().unwrap();
        assert!(volume.set(0.45).is_err());
        assert!(volume.restore(original).is_err());
        volume.restore(original).unwrap();
        assert_eq!(writes, ["70 0.72"]);
    }

    #[test]
    fn pulse_fades_and_restores_by_name_and_rejects_ambiguous_defaults() {
        let mut calls = [
            ("get-default-sink", "speaker\n"),
            ("get-sink-volume speaker", "Volume: 40% 80%"),
            ("set-sink-volume speaker 20% 40%", ""),
            ("set-sink-volume speaker 40% 80%", ""),
            ("get-default-sink", "phones"),
            ("get-sink-volume phones", "Volume: 19%"),
            ("get-default-sink", "@DEFAULT_SINK@"),
            ("get-default-sink", "42"),
            ("get-default-sink", ""),
            ("get-default-sink", "--help"),
        ]
        .into_iter();
        let mut volume = PercentVolume::new(LinuxVolume::new(
            AudioTool::PulseAudio(None),
            |program: &str, args: &[&str]| {
                assert_eq!(program, "pactl");
                let (expected, reply) = calls.next().unwrap();
                assert_eq!(args.join(" "), expected);
                Ok(reply.into())
            },
        ));
        let original = volume.get().unwrap();
        volume.set(0.30).unwrap();
        volume.set(0.304).unwrap();
        volume.restore(original).unwrap();
        assert_eq!(volume.get().unwrap(), 0.19);
        for _ in 0..4 {
            assert!(volume.get().is_err());
            assert!(volume.restore(original).is_err());
        }
        assert!(calls.next().is_none());
    }

    #[test]
    fn pulse_distinguishes_silence_from_a_capture_that_rounds_to_zero() {
        let mut writes = Vec::new();
        let mut volume = PercentVolume::new(LinuxVolume::new(
            AudioTool::PulseAudio(None),
            |_: &str, args: &[&str]| match args {
                ["get-default-sink"] => Ok("speaker".into()),
                ["get-sink-volume", "speaker"] => Ok("Volume: mono: 200 / 0% / -150.92 dB".into()),
                ["set-sink-volume", "speaker", value] => {
                    writes.push(value.to_string());
                    Ok(String::new())
                }
                _ => panic!("unexpected command {args:?}"),
            },
        ));
        let original = volume.get().unwrap();
        volume.restore(0.0).unwrap();
        volume.restore(original).unwrap();
        assert_eq!(writes, ["0", "200"]);
    }

    #[test]
    fn pipewire_levels_preserve_muted_scalar_and_clamp_amplification() {
        assert_eq!(parse_wpctl("Volume: 0.42 [MUTED]\n").unwrap(), 0.42);
        let mut volume = discover_volume(|_, args| match args {
            ["inspect", _] => Ok("id 70, type PipeWire:Interface:Node\n  * object.serial = \"75\"\n  * node.name = \"speaker\"".into()),
            ["get-volume", "70"] => Ok("Volume: 1.50".into()),
            _ => panic!("unexpected command {args:?}"),
        }).unwrap();
        assert_eq!(volume.get().unwrap(), 1.0);
        assert!(volume.validate_capture().is_err());
        for value in ["", "Volume: NaN", "Volume: -0.2", "Error: 0.8"] {
            assert!(parse_wpctl(value).is_err());
        }
    }

    #[test]
    fn pulse_and_alsa_preserve_native_steps_and_balance() {
        for (tool, expected) in [
            (
                AudioTool::PulseAudio(None),
                [
                    "set-sink-volume speaker 20098 10049",
                    "set-sink-volume speaker 32768 16384",
                ],
            ),
            (
                AudioTool::Alsa,
                [
                    "-M set Master playback 31%,15%",
                    "-M set Master playback 32,16",
                ],
            ),
        ] {
            let mut writes = Vec::new();
            let run = |program: &str, args: &[&str]| match (program, args) {
                ("pactl", ["get-default-sink"]) => Ok("speaker".into()),
                ("pactl", ["get-sink-volume", "speaker"]) => Ok(concat!(
                    "Volume: front-left: 32768 / 50% / -18.06 dB, ",
                    "front-right: 16384 / 25% / -36.12 dB",
                )
                .into()),
                ("amixer", ["-M", "get", "Master"]) => Ok(concat!(
                    "Simple mixer control 'Master',0\n",
                    "  Playback channels: Front Left - Front Right\n",
                    "  Limits: Playback 0 - 64\n",
                    "  Front Left: Playback 32 [50%] [-18.00dB] [on]\n",
                    "  Front Right: Playback 16 [25%] [-36.00dB] [off] Capture 99 [99%]\n",
                )
                .into()),
                ("pactl", ["set-sink-volume", ..]) | ("amixer", ["-M", "set", ..]) => {
                    writes.push(args.join(" "));
                    Ok(String::new())
                }
                _ => panic!("unexpected command {args:?}"),
            };
            let mut volume = PercentVolume::new(LinuxVolume::new(tool, run));
            let level = volume.get().unwrap();
            assert_eq!(level, 0.375);
            volume.set(0.23).unwrap();
            volume.restore(level).unwrap();
            assert_eq!(writes, expected);
        }
    }

    #[test]
    fn alsa_restores_negative_native_steps_as_percentages() {
        let mut writes = Vec::new();
        let run = |program: &str, args: &[&str]| match (program, args) {
            ("amixer", ["-M", "get", "Master"]) => Ok(concat!(
                "  Playback channels: Mono\n",
                "  Limits: Playback -10239 - 400\n",
                "  Mono: Playback -2000 [77%] [-20.00dB] [on]\n",
            )
            .into()),
            ("amixer", ["-M", "set", "Master", "playback", value]) => {
                writes.push(value.to_string());
                Ok(String::new())
            }
            _ => panic!("unexpected command {args:?}"),
        };
        let mut volume = PercentVolume::new(LinuxVolume::new(AudioTool::Alsa, run));
        let original = volume.get().unwrap();
        assert_eq!(original, 0.77);
        volume.set(0.4).unwrap();
        volume.restore(original).unwrap();
        assert_eq!(writes, ["40%", "77%"]);
    }

    #[test]
    fn hardware_preflight_checks_each_channel_of_the_selected_tool() {
        for output in ["Volume: 40% 120%", "Volume: 65537 / 100% / 0 dB"] {
            let backend = discover_volume(|program, args| match (program, args) {
                ("wpctl", ["inspect", _]) => bail!("missing node identity"),
                ("wpctl", ["get-volume", _]) => Ok("Volume: 0.60".into()),
                ("pactl", ["get-default-sink"]) => Ok("speaker".into()),
                ("pactl", ["get-sink-volume", "speaker"]) => Ok(output.into()),
                _ => panic!("unexpected command {args:?}"),
            })
            .unwrap();
            assert!(backend.validate_capture().is_err());
        }
        for value in ["NaN", "-5", "inf"] {
            assert!(parse_pactl(&format!("Volume: {value}%")).is_err());
            assert!(parse_amixer(&format!("Playback 1 [{value}%]")).is_err());
        }
        for output in ["", "Volume: front-left: 50%, front-right: unknown"] {
            assert!(parse_pactl(output).is_err());
        }
        for output in [
            "",
            "Playback --2000 [77%]",
            "Playback 32 [50%]\nPlayback 16 [unknown]",
            "Playback 32 [50%]\nPlayback 16 [unknown] Capture 15 [30%]",
            "Playback 32 [50%]\nPlayback",
        ] {
            assert!(
                parse_amixer(output)
                    .and_then(|channels| average(&channels))
                    .is_err()
            );
        }
    }

    #[test]
    fn hardware_checks_revalidate_the_selected_output_before_each_capture() {
        let mut names = ["speaker", "phones", "speaker"].into_iter();
        let mut levels = ["Volume: 20%", "Volume: 40%", "Volume: 120%"].into_iter();
        let mut backend = LinuxVolume::new(
            AudioTool::PulseAudio(None),
            |_: &str, args: &[&str]| match args {
                ["get-default-sink"] => Ok(names.next().unwrap().into()),
                ["get-sink-volume", _] => Ok(levels.next().unwrap().into()),
                _ => panic!("unexpected write {args:?}"),
            },
        );
        backend.get().unwrap();
        backend.pinned = Some((backend.tool.clone(), backend.channels.len()));
        for _ in 0..2 {
            assert!(backend.get().is_err());
            assert!(backend.write_percent(20, 0.2).is_err());
        }
    }

    #[test]
    fn hardware_checks_reject_a_different_monitor_before_recapture() {
        let tool = FakeDdc::with(&[(9, FakeDisplay::new(80, 100))]);
        let ddc = DdcDisplays::discover(tool.clone(), QUICK).unwrap();
        let mut group = DisplayGroup::new(LinuxDisplays {
            backlights: Vec::new(),
            pinned: Some(ddc.identities()),
            ddc: Some(ddc),
        });
        group.get().unwrap();
        let original = tool.bench().detect.clone().unwrap();
        tool.bench().detect = Some(original.replace(":SN", ":OTHER"));
        assert!(group.get().is_err());
        assert!(group.set(0.4).is_err());
        assert!(tool.writes().is_empty());
    }

    #[test]
    fn backlight_math_rejects_invalid_driver_ranges() {
        assert_eq!(normalized_backlight(25, 100).unwrap(), 0.25);
        assert_eq!(normalized_backlight(0, 100).unwrap(), 0.0);
        assert!(normalized_backlight(1, 0).is_err());
        assert!(normalized_backlight(101, 100).is_err());
    }
}
