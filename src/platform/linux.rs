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
    normalized, process,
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
    ensure!(level >= 0.0, "negative wpctl volume");
    normalized(level)
}

fn percentage_average<'a>(values: impl Iterator<Item = &'a str>) -> Result<f32> {
    let mut total = 0.0;
    let mut count = 0;
    for value in values {
        let percent: f32 = value.parse().context("parsing audio percentage")?;
        ensure!(
            percent.is_finite() && percent >= 0.0,
            "invalid audio percentage"
        );
        total += percent.min(100.0) / 100.0;
        count += 1;
    }
    ensure!(count > 0, "no channel volume percentages found");
    Ok(total / count as f32)
}

fn parse_pactl(output: &str) -> Result<f32> {
    percentage_average(
        output
            .split_whitespace()
            .filter_map(|word| word.strip_suffix('%')),
    )
}

fn parse_amixer(output: &str) -> Result<f32> {
    // Only playback lines, never Capture percentages or dB values.
    percentage_average(
        output
            .lines()
            .filter(|line| line.contains("Playback"))
            .flat_map(str::split_whitespace)
            .filter_map(|word| word.strip_prefix('[')?.strip_suffix("%]")),
    )
}

/// PipeWire can reuse a numeric node ID after a device disconnects.
#[derive(Debug, PartialEq)]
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

#[derive(Debug)]
enum AudioTool {
    PipeWire(Option<PipeWireSink>),
    PulseAudio(Option<String>),
    Alsa,
}

struct LinuxVolume<F>(AudioTool, F);

impl<F: FnMut(&str, &[&str]) -> Result<String> + Send> PercentOutput for LinuxVolume<F> {
    fn get(&mut self) -> Result<f32> {
        let Self(tool, run) = self;
        match tool {
            AudioTool::PipeWire(captured) => {
                *captured = None;
                let sink =
                    PipeWireSink::parse(&run("wpctl", &["inspect", "@DEFAULT_AUDIO_SINK@"])?)?;
                let level = parse_wpctl(&run("wpctl", &["get-volume", &sink.id])?)?;
                *captured = Some(sink);
                Ok(level)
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
                Ok(level)
            }
            AudioTool::Alsa => parse_amixer(&run("amixer", &["-M", "get", "Master"])?),
        }
    }

    fn write_percent(&mut self, percent: u8) -> Result<()> {
        let Self(tool, run) = self;
        let arg = format!("{percent}%");
        match tool {
            AudioTool::PipeWire(Some(sink)) => {
                // Only inspect on actual writes, after the unchanged-percent skip.
                sink.refresh(run)?;
                run(
                    "wpctl",
                    &[
                        "set-volume",
                        &sink.id,
                        &format!("{}", f32::from(percent) / 100.0),
                    ],
                )?;
            }
            AudioTool::PulseAudio(Some(name)) => {
                run("pactl", &["set-sink-volume", name, &arg])?;
            }
            AudioTool::Alsa => {
                run("amixer", &["-M", "set", "Master", &arg])?;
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
        if let Some(ddc) = self.ddc.as_mut() {
            let (captured, ddc_failure) = ddc.capture();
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
                    bus,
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
    (!backlights.is_empty() || ddc.is_some()).then_some(LinuxDisplays { backlights, ddc })
}

pub fn backends() -> Backends {
    let brightness =
        displays().map(|displays| Box::new(DisplayGroup::new(displays)) as Box<dyn Brightness>);
    let mut volume = None;
    for (tool_name, tool) in [
        ("PipeWire", AudioTool::PipeWire(None)),
        ("PulseAudio", AudioTool::PulseAudio(None)),
        ("ALSA", AudioTool::Alsa),
    ] {
        let mut backend = PercentVolume::new(LinuxVolume(tool, command));
        match backend.get() {
            Ok(_) => {
                volume = Some(Box::new(backend) as Box<dyn Volume>);
                break;
            }
            Err(error) => log::debug!("{tool_name} volume unavailable: {error:#}"),
        }
    }
    Backends {
        brightness,
        volume,
        power: Box::new(LinuxPower),
        hibernate_supported: hibernate_supported(),
    }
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
        dir: &Path,
        backlights: &[(&str, u32)],
        ddc: &[(u32, FakeDisplay)],
    ) -> (DisplayGroup<LinuxDisplays<FakeDdc>>, FakeDdc) {
        let tool = FakeDdc::with(ddc);
        let displays = LinuxDisplays {
            backlights: backlight_devices(dir, backlights),
            ddc: Some(DdcDisplays::discover(tool.clone(), QUICK).unwrap()),
        };
        (DisplayGroup::new(displays), tool)
    }

    #[test]
    fn backlights_and_ddc_displays_fade_and_restore_together() {
        let dir = tempfile::tempdir().unwrap();
        let dir = dir.path();
        let (mut group, tool) = mixed(
            dir,
            &[("panel", 60)],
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
        let dir = tempfile::tempdir().unwrap();
        let (mut group, tool) = mixed(dir.path(), &[], &[(13, FakeDisplay::new(63, 100))]);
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
        let dir = tempfile::tempdir().unwrap();
        let (mut group, tool) = mixed(dir.path(), &[], &[(9, FakeDisplay::new(80, 100))]);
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
        let dir = tempfile::tempdir().unwrap();
        let (mut group, tool) = mixed(dir.path(), &[], &[(9, FakeDisplay::new(80, 100))]);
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
        let (mut group, tool) = mixed(dir, &[("panel", 80)], &[(9, FakeDisplay::new(80, 100))]);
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
        let dir = tempfile::tempdir().unwrap();
        let (mut group, tool) = mixed(dir.path(), &[], &[(9, FakeDisplay::new(80, 100))]);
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
        let dir = tempfile::tempdir().unwrap();
        let (mut group, tool) = mixed(dir.path(), &[], &[(9, FakeDisplay::new(80, 100))]);
        group.get().unwrap();
        tool.bench().displays.get_mut(&9).unwrap().silent = true;
        assert!(!group.set(0.4).unwrap_err().is::<Partial>());
    }

    #[test]
    fn ddc_displays_connected_later_join_the_next_capture() {
        let dir = tempfile::tempdir().unwrap();
        let (mut group, tool) = mixed(dir.path(), &[], &[(9, FakeDisplay::new(80, 100))]);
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
        let (mut group, tool) = mixed(dir, &[("panel", 60)], &[(9, FakeDisplay::new(80, 100))]);
        tool.bench().displays.get_mut(&9).unwrap().silent = true;
        assert_eq!(group.get().unwrap(), 0.6);
        group.set(0.3).unwrap();
        assert_eq!(value(dir, "panel"), 30);
        assert!(tool.writes().is_empty());
        // With nothing else to read, the failure explains why.
        let (mut group, tool) = mixed(
            dir.join("none").as_path(),
            &[],
            &[(9, FakeDisplay::new(80, 100))],
        );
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
                    bus,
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
        let _guard = RestoreDdc {
            displays: DdcDisplays::discover(Ddcutil, Retry::DEFAULT)?,
            originals: originals.clone(),
        };
        let mut group = DisplayGroup::new(LinuxDisplays {
            backlights: Vec::new(),
            ddc: Some(DdcDisplays::discover(Ddcutil, Retry::DEFAULT)?),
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
        let mut volume = PercentVolume::new(LinuxVolume(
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
        let mut volume = PercentVolume::new(LinuxVolume(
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
        let mut volume = PercentVolume::new(LinuxVolume(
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
        let mut names = ["speaker", "phones", "@DEFAULT_SINK@", "42", "", "--help"].into_iter();
        let mut volume = PercentVolume::new(LinuxVolume(
            AudioTool::PulseAudio(None),
            |program: &str, args: &[&str]| {
                assert_eq!(program, "pactl");
                match args {
                    ["get-default-sink"] => Ok(format!("{}\n", names.next().unwrap())),
                    ["get-sink-volume", "speaker"] => Ok("Volume: 72%".into()),
                    ["set-sink-volume", "speaker", "45%" | "72%"] => Ok(String::new()),
                    ["get-sink-volume", "phones"] => Ok("Volume: 19%".into()),
                    _ => panic!("unexpected command {args:?}"),
                }
            },
        ));
        let original = volume.get().unwrap();
        volume.set(0.45).unwrap();
        volume.restore(original).unwrap();
        assert_eq!(volume.get().unwrap(), 0.19);
        for _ in 0..4 {
            assert!(volume.get().is_err());
            assert!(volume.restore(original).is_err());
        }
    }

    #[test]
    fn pipewire_levels_preserve_muted_scalar_and_clamp_amplification() {
        assert_eq!(parse_wpctl("Volume: 0.42 [MUTED]\n").unwrap(), 0.42);
        assert_eq!(parse_wpctl("Volume: 1.50").unwrap(), 1.0);
        for value in ["", "Volume: NaN", "Volume: -0.2", "Error: 0.8"] {
            assert!(parse_wpctl(value).is_err());
        }
    }

    #[test]
    fn pulse_and_alsa_average_channels_without_mistaking_decibels_for_volume() {
        assert_eq!(
            parse_pactl(
                "Volume: front-left: 32768 / 50% / -18.06 dB, front-right: 16384 / 25% / -36.12 dB"
            )
            .unwrap(),
            0.375
        );
        assert_eq!(parse_amixer("Simple mixer control 'Master',0\n  Front Left: Playback 32 [50%] [-18.00dB] [on]\n  Front Right: Playback 16 [25%] [-36.00dB] [off]\n").unwrap(), 0.375);
        for value in ["", "Playback [NaN%]", "Playback [-5%]"] {
            assert!(parse_pactl(value).is_err());
            assert!(parse_amixer(value).is_err());
        }
    }

    #[test]
    fn backlight_math_rejects_invalid_driver_ranges() {
        assert_eq!(normalized_backlight(25, 100).unwrap(), 0.25);
        assert_eq!(normalized_backlight(0, 100).unwrap(), 0.0);
        assert!(normalized_backlight(1, 0).is_err());
        assert!(normalized_backlight(101, 100).is_err());
    }
}
