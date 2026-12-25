//! External displays' brightness over DDC/CI (VCP feature 0x10), through the
//! `ddcutil` command-line tool, which talks to each display on its I2C bus.
//!
//! The engine writes brightness on its own thread, once per fade step, so a slow
//! display holds up the next tick. DDC/CI is slow and some displays drop requests:
//! of the two measured here, one answers a read in 44–450 ms (usually about 45 ms)
//! and the other in 113–277 ms, failing about one read in six within a few
//! milliseconds. So:
//!
//! - A display is written only when its integer VCP value changes. [`DisplayGroup`]
//!   already skips unchanged values, so a fade from 63 to 6 writes each display
//!   once per value it passes, 58 times (its first step writes the original value),
//!   however long it lasts, then once more to restore. That also bounds wear on
//!   displays that store brightness in non-volatile memory on every write.
//! - Every display is read and written on a thread of its own, so a pass takes as
//!   long as the slowest display, not their sum.
//! - Displays identified by serial share one detection before the writes
//!   begin, with the same ten-second deadline as capture. Other displays
//!   check EDID on every attempt. VCP commands have a two-second timeout,
//!   and retries start only in the first second after detection. Allow up
//!   to three seconds for a write and two more to verify a restore.
//! - There is no further rate limit. Holding a value back would need a later write
//!   that the engine never asks for: it stops calling once the fade reaches its
//!   target and holds there.
//! - Fade steps skip ddcutil's read-back. A restore reads the display back, and
//!   accepts the level within one percent, since some displays round what they
//!   are sent.
//!
//! [`DisplayGroup`]: super::display_group::DisplayGroup

use std::{
    collections::BTreeMap,
    process::Command,
    thread,
    time::{Duration, Instant},
};

use anyhow::{Context, Result, bail, ensure};

use super::{display_group::CapturedDisplay, process};

/// One VCP command. A read that succeeded took at most 450 ms here.
const CALL_TIMEOUT: Duration = Duration::from_secs(2);

#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) enum DdcMode {
    Normal,
    Direct,
}

impl DdcMode {
    fn options(self) -> &'static [&'static str] {
        match self {
            Self::Normal => &[],
            Self::Direct => &[
                "--skip-ddc-checks",
                "--disable-dynamic-sleep",
                "--sleep-multiplier=2",
            ],
        }
    }
}

/// The ddcutil commands Nightcap runs, so tests can stand in for the displays.
pub(super) trait DdcTool: Sync {
    /// `ddcutil detect --terse` output.
    fn detect(&self, timeout: Duration) -> Result<String>;
    fn edid(&self, display: &Detected) -> Option<Vec<u8>>;
    /// `ddcutil getvcp 10 --terse` output for one I2C bus.
    fn read_brightness(&self, bus: u32, mode: DdcMode) -> Result<String>;
    /// Sets VCP 0x10 without ddcutil's read-back.
    fn write_brightness(&self, bus: u32, value: u32, mode: DdcMode) -> Result<()>;
}

pub(super) struct Ddcutil;

fn ddcutil(args: &[&str], timeout: Duration) -> Result<String> {
    process::run(
        Command::new("ddcutil").args(args).env("LC_ALL", "C"),
        timeout,
    )
}

impl DdcTool for Ddcutil {
    fn detect(&self, timeout: Duration) -> Result<String> {
        ddcutil(&["detect", "--terse"], timeout)
    }

    fn edid(&self, display: &Detected) -> Option<Vec<u8>> {
        drm_edid(std::path::Path::new("/sys/class/drm"), display)
    }

    fn read_brightness(&self, bus: u32, mode: DdcMode) -> Result<String> {
        let bus = bus.to_string();
        let mut args = vec!["getvcp", "10", "--bus", &bus, "--terse"];
        args.extend_from_slice(mode.options());
        ddcutil(&args, CALL_TIMEOUT)
    }

    fn write_brightness(&self, bus: u32, value: u32, mode: DdcMode) -> Result<()> {
        let bus = bus.to_string();
        let value = value.to_string();
        let mut args = vec!["setvcp", "10", &value, "--bus", &bus, "--noverify"];
        args.extend_from_slice(mode.options());
        ddcutil(&args, CALL_TIMEOUT).map(drop)
    }
}

/// A display ddcutil reported, valid or not.
#[derive(Clone, Debug, PartialEq)]
pub(super) struct Detected {
    pub(super) bus: u32,
    pub(super) name: String,
    connector: Option<String>,
    monitor: Option<String>,
    /// ddcutil confirmed DDC/CI. A display that dropped one of detection's requests
    /// is reported invalid, so invalid ones are still tried.
    pub(super) valid: bool,
}

// The connector must still route to this bus. DisplayPort AUX and HDMI
// adapters can use different buses on the same physical connector.
fn drm_edid(root: &std::path::Path, display: &Detected) -> Option<Vec<u8>> {
    let connector = display.connector.as_deref()?;
    if !connector.starts_with("card") || connector.contains(['/', '\\']) {
        return None;
    }
    let dir = root.join(connector);
    let bus = format!("i2c-{}", display.bus);
    if !dir.join(&bus).is_dir()
        && !std::fs::read_link(dir.join("ddc"))
            .ok()
            .is_some_and(|target| target.ends_with(&bus))
    {
        return None;
    }
    let edid = std::fs::read(dir.join("edid")).ok()?;
    (edid.len() >= 128 && edid.starts_with(&[0, 255, 255, 255, 255, 255, 255, 0])).then_some(edid)
}

#[derive(Clone, Eq, PartialEq)]
pub(super) enum MonitorId {
    Edid(Vec<u8>),
    // Drivers without DRM bus links require a new detection before writing.
    Serial(String),
}

/// Built-in panels take their brightness from the backlight, never DDC/CI.
fn internal_connector(connector: &str) -> bool {
    connector
        .split('-')
        .any(|part| matches!(part, "eDP" | "LVDS" | "DSI"))
}

/// Parses `ddcutil detect --terse`: blocks headed `Display N` or `Invalid
/// display`, each with indented `field: value` lines. Phantom displays, USB
/// displays, built-in panels and anything else are left out.
pub(super) fn parse_detect(output: &str) -> Vec<Detected> {
    #[derive(Default)]
    struct Block {
        valid: bool,
        bus: Option<u32>,
        connector: Option<String>,
        monitor: Option<String>,
    }
    let mut found: Vec<Detected> = Vec::new();
    let mut flush = |block: Option<Block>| {
        let Some(block) = block else { return };
        let Some(bus) = block.bus else { return };
        if block.connector.as_deref().is_some_and(internal_connector) {
            return;
        }
        let model = block
            .monitor
            .as_deref()
            .and_then(|monitor| monitor.split(':').nth(1))
            .map(str::trim)
            .filter(|model| !model.is_empty());
        let fallback = format!("display on i2c-{bus}");
        let name = model.map_or_else(|| fallback.clone(), |model| format!("{model} (i2c-{bus})"));
        let monitor = block.monitor.filter(|id| {
            id.split(':')
                .nth(2)
                .is_some_and(|serial| !serial.trim().is_empty())
        });
        match found.iter_mut().find(|display| display.bus == bus) {
            // A display reported twice keeps whichever block named its model.
            Some(display) => {
                display.valid |= block.valid;
                display.monitor = display.monitor.take().or(monitor);
                display.connector = display.connector.take().or(block.connector);
                if display.name == fallback {
                    display.name = name;
                }
            }
            None => found.push(Detected {
                bus,
                name,
                monitor,
                connector: block.connector,
                valid: block.valid,
            }),
        }
    };
    let mut block = None;
    for line in output.lines() {
        if line.trim().is_empty() {
            continue;
        }
        if !line.starts_with(char::is_whitespace) {
            flush(block.take());
            let header = line.trim();
            let valid = header
                .strip_prefix("Display ")
                .is_some_and(|number| number.trim().parse::<u32>().is_ok());
            if valid || header.eq_ignore_ascii_case("Invalid display") {
                block = Some(Block {
                    valid,
                    ..Block::default()
                });
            }
            continue;
        }
        let Some(current) = block.as_mut() else {
            continue;
        };
        let Some((field, value)) = line.trim().split_once(':') else {
            continue;
        };
        let value = value.trim();
        match field.trim() {
            "I2C bus" => {
                current.bus = value
                    .strip_prefix("/dev/i2c-")
                    .and_then(|bus| bus.parse().ok());
            }
            "DRM connector" => current.connector = Some(value.to_owned()),
            "Monitor" => current.monitor = Some(value.to_owned()),
            _ => {}
        }
    }
    flush(block);
    found
}

/// Parses `ddcutil getvcp 10 --terse` (`VCP 10 C <current> <max>`) into the current
/// and maximum values. ddcutil prints its errors on standard output too.
pub(super) fn parse_brightness(output: &str) -> Result<(u32, u32)> {
    for line in output.lines() {
        let words: Vec<_> = line.split_whitespace().collect();
        let ["VCP", code, rest @ ..] = words.as_slice() else {
            continue;
        };
        if !matches!(code.to_ascii_lowercase().as_str(), "10" | "x10" | "0x10") {
            continue;
        }
        let ["C", current, max] = rest else {
            bail!("ddcutil reported `{}`", line.trim());
        };
        let current: u32 = current.parse().context("parsing DDC/CI brightness")?;
        let max: u32 = max.parse().context("parsing DDC/CI maximum brightness")?;
        ensure!(
            max > 0 && current <= max,
            "invalid DDC/CI brightness {current}/{max}"
        );
        return Ok((current, max));
    }
    let output = output.trim();
    if output.is_empty() {
        bail!("ddcutil printed no brightness");
    }
    bail!(
        "ddcutil printed no brightness: {}",
        process::excerpt(output)
    )
}

/// How often and for how long a failed ddcutil call is tried again.
#[derive(Clone, Copy, Debug)]
pub(super) struct Retry {
    pub(super) attempts: u32,
    /// No new try starts once the first is this old.
    pub(super) window: Duration,
    pub(super) pause: Duration,
}

impl Retry {
    /// Allow up to five attempts for quick failures, fewer when a tool stalls.
    pub(super) const DEFAULT: Self = Self {
        attempts: 5,
        window: Duration::from_secs(1),
        pause: Duration::from_millis(100),
    };

    fn run<T>(self, mut mode: DdcMode, mut attempt: impl FnMut(DdcMode) -> Result<T>) -> Result<T> {
        let started = Instant::now();
        let mut tries = 0;
        let mut direct_supported = true;
        loop {
            tries += 1;
            match attempt(mode) {
                Ok(value) => return Ok(value),
                // An older ddcutil may reject these options before touching
                // the bus. Keep its remaining attempts in normal mode.
                Err(error)
                    if mode == DdcMode::Direct
                        && error.to_string().contains("Unknown option")
                        && started.elapsed() < self.window =>
                {
                    direct_supported = false;
                    mode = DdcMode::Normal;
                    tries -= 1;
                }
                Err(_) if tries < self.attempts && started.elapsed() + self.pause < self.window => {
                    mode = if direct_supported && mode == DdcMode::Normal {
                        DdcMode::Direct
                    } else {
                        DdcMode::Normal
                    };
                    thread::sleep(self.pause);
                }
                Err(error) if tries > 1 => {
                    return Err(error.context(format!("after {tries} tries")));
                }
                Err(error) => return Err(error),
            }
        }
    }
}

/// Runs `work` on every item at once, each on a thread of its own, and returns the
/// results in order. One that cannot get a thread runs on the caller's.
fn each_at_once<I: Sync, T: Send>(items: &[I], work: impl Fn(&I) -> T + Sync) -> Vec<T> {
    if items.len() < 2 {
        return items.iter().map(&work).collect();
    }
    let work = &work;
    thread::scope(|scope| {
        let running: Vec<_> = items
            .iter()
            .map(|item| {
                thread::Builder::new()
                    .name("nightcap-ddc".into())
                    .spawn_scoped(scope, move || work(item))
                    .map_err(|error| {
                        log::debug!("Running a DDC/CI call inline: {error}");
                        item
                    })
            })
            .collect();
        running
            .into_iter()
            .map(|running| match running {
                Ok(handle) => handle
                    .join()
                    .unwrap_or_else(|panic| std::panic::resume_unwind(panic)),
                Err(item) => work(item),
            })
            .collect()
    })
}

pub(super) type DdcWrite = super::display_group::DisplayWrite<u32>;

/// The DDC/CI displays ddcutil found, by I2C bus.
pub(super) struct DdcDisplays<T: DdcTool> {
    tool: T,
    displays: BTreeMap<u32, Detected>,
    captured: BTreeMap<u32, (DdcMode, MonitorId)>,
    retry: Retry,
}

impl<T: DdcTool> DdcDisplays<T> {
    /// Finds the displays that answer a brightness read now. An error means none do.
    pub(super) fn discover(tool: T, retry: Retry) -> Result<Self> {
        let mut displays = Self {
            tool,
            displays: BTreeMap::new(),
            captured: BTreeMap::new(),
            retry,
        };
        let (captured, failure) = displays.capture();
        if captured.is_empty() {
            return Err(failure.unwrap_or_else(|| anyhow::anyhow!("no DDC/CI displays found")));
        }
        Ok(displays)
    }

    fn name(&self, bus: u32) -> String {
        self.displays.get(&bus).map_or_else(
            || format!("display on i2c-{bus}"),
            |display| display.name.clone(),
        )
    }

    /// Detects the displays again, to follow ones connected or moved since, then
    /// reads each. Returns the displays read and the last failure, if any. A failed
    /// detection keeps known buses where a fresh EDID is available.
    pub(super) fn capture(&mut self) -> (Vec<CapturedDisplay<u32>>, Option<anyhow::Error>) {
        let mut failure = None;
        match self.tool.detect(process::TIMEOUT) {
            Ok(output) => {
                self.displays = parse_detect(&output)
                    .into_iter()
                    .map(|display| (display.bus, display))
                    .collect();
            }
            Err(error) => {
                log::warn!("Detecting DDC/CI displays failed: {error:#}");
                failure = Some(error.context("detecting DDC/CI displays"));
            }
        }
        let displays: Vec<_> = self.displays.values().collect();
        let detected = failure.is_none();
        let retry = self.retry;
        let tool = &self.tool;
        let reads = each_at_once(&displays, |display| {
            // Some monitors answer VCP 10 with longer sleeps but drop
            // ddcutil's preliminary probes. Keep the working mode for writes.
            let identity = tool
                .edid(display)
                .map(MonitorId::Edid)
                .or_else(|| {
                    display
                        .monitor
                        .clone()
                        .filter(|_| detected)
                        .map(MonitorId::Serial)
                })
                .context("no EDID or serial to identify this display")?;
            let (level, mode) = retry.run(DdcMode::Normal, |mode| {
                let level = parse_brightness(&tool.read_brightness(display.bus, mode)?)?;
                Ok((level, mode))
            })?;
            Ok::<_, anyhow::Error>((level, mode, identity))
        });
        let mut captured = Vec::new();
        self.captured.clear();
        for (display, read) in displays.into_iter().zip(reads) {
            match read {
                Ok(((current, max), mode, identity)) => {
                    self.captured.insert(display.bus, (mode, identity));
                    captured.push(CapturedDisplay {
                        key: display.bus,
                        level: current as f32 / max as f32,
                        min: 0,
                        max,
                    });
                }
                Err(error) => {
                    let error = error.context(format!("reading {}", display.name));
                    // ddcutil found the bus but not DDC/CI on it: perhaps a display
                    // with DDC/CI turned off.
                    if display.valid {
                        log::warn!("Skipping DDC/CI display: {error:#}");
                    } else {
                        log::debug!("Skipping DDC/CI display: {error:#}");
                    }
                    failure = Some(error);
                }
            }
        }
        (captured, failure)
    }

    #[cfg(any(test, feature = "testing"))]
    pub(super) fn identities(&self) -> Vec<(u32, MonitorId)> {
        self.captured
            .iter()
            .map(|(&bus, (_, id))| (bus, id.clone()))
            .collect()
    }

    /// Attempts every write at once and returns one result per write, in order.
    pub(super) fn write(&self, writes: &[DdcWrite]) -> Vec<Result<()>> {
        let retry = self.retry;
        let tool = &self.tool;
        // Detection probes every bus. Finish it before competing VCP calls
        // start, without using up the retry window for a dropped write.
        let needs_serials = writes.iter().any(|write| {
            matches!(
                self.captured.get(&write.key),
                Some((_, MonitorId::Serial(_)))
            )
        });
        let serials = if needs_serials {
            tool.detect(process::TIMEOUT)
                .map(|output| parse_detect(&output))
        } else {
            Ok(Vec::new())
        };
        let results = each_at_once(writes, |write| {
            let (mode, identity) = self
                .captured
                .get(&write.key)
                .context("monitor was not captured")?;
            if let MonitorId::Serial(id) = identity {
                let current = serials
                    .as_ref()
                    .map_err(|error| anyhow::anyhow!("detecting DDC/CI displays: {error:#}"))?;
                ensure!(
                    current
                        .iter()
                        .any(|display| display.bus == write.key
                            && display.monitor.as_ref() == Some(id)),
                    "captured DDC/CI monitor is missing or changed"
                );
            }
            retry.run(*mode, |mode| {
                if let MonitorId::Edid(id) = identity {
                    ensure!(
                        tool.edid(&self.displays[&write.key]).as_ref() == Some(id),
                        "captured DDC/CI monitor is missing or changed"
                    );
                }
                tool.write_brightness(write.key, write.value, mode)?;
                if write.restoring {
                    let (current, max) = parse_brightness(&tool.read_brightness(write.key, mode)?)?;
                    ensure!(
                        current.abs_diff(write.value) <= (max / 100).max(1),
                        "reads {current} after restoring {}",
                        write.value
                    );
                }
                Ok(())
            })
        });
        writes
            .iter()
            .zip(results)
            .map(|(write, result)| {
                result.with_context(|| format!("setting {} brightness", self.name(write.key)))
            })
            .collect()
    }
}

#[cfg(test)]
pub(super) mod tests {
    use std::sync::{Arc, Mutex};

    use super::*;

    /// Output captured from ddcutil 3.0.2 with two displays, one of which ddcutil
    /// sometimes fails to confirm.
    const DETECTED: &str = "Display 1
   I2C bus:          /dev/i2c-9
   DRM connector:    card1-HDMI-A-1
   drm_connector_id: 482
   Monitor:          SAM:LU28R55:HCPN101032

Display 2
   I2C bus:          /dev/i2c-13
   DRM connector:    card1-DP-3
   drm_connector_id: 474
   Monitor:          MSI:MPG 274U E16M:CF0H235800411

";

    #[derive(Clone, Debug)]
    pub(crate) struct FakeDisplay {
        pub(crate) value: u32,
        pub(crate) max: u32,
        /// The next this many calls fail quickly, as a display that drops requests.
        pub(crate) dropped: u32,
        /// Every call fails, as a display that was switched off.
        pub(crate) silent: bool,
        /// Writes report success but change nothing.
        pub(crate) ignores_writes: bool,
    }

    impl FakeDisplay {
        pub(crate) fn new(value: u32, max: u32) -> Self {
            Self {
                value,
                max,
                dropped: 0,
                silent: false,
                ignores_writes: false,
            }
        }
    }

    #[derive(Default)]
    pub(crate) struct Bench {
        pub(crate) detect: Option<String>,
        pub(crate) detect_fails: bool,
        detect_timeouts: Vec<Duration>,
        detect_delay: Duration,
        pub(crate) displays: BTreeMap<u32, FakeDisplay>,
        pub(crate) writes: Vec<(u32, u32)>,
        pub(crate) reads: usize,
        pub(crate) read_modes: Vec<DdcMode>,
        write_modes: Vec<DdcMode>,
        edid: Option<Vec<u8>>,
        direct_only: bool,
    }

    /// Displays on fake I2C buses, answering as ddcutil would.
    #[derive(Clone, Default)]
    pub(crate) struct FakeDdc(pub(crate) Arc<Mutex<Bench>>);

    impl FakeDdc {
        pub(crate) fn with(displays: &[(u32, FakeDisplay)]) -> Self {
            let mut detect = String::new();
            for (index, (bus, _)) in displays.iter().enumerate() {
                detect.push_str(&format!(
                    "Display {}\n   I2C bus:  /dev/i2c-{bus}\n   DRM connector: card0-DP-{index}\n   Monitor:  ACME:Model {bus}:SN\n\n",
                    index + 1
                ));
            }
            Self(Arc::new(Mutex::new(Bench {
                detect: Some(detect),
                displays: displays.iter().cloned().collect(),
                ..Bench::default()
            })))
        }

        pub(crate) fn bench(&self) -> std::sync::MutexGuard<'_, Bench> {
            self.0.lock().unwrap()
        }

        pub(crate) fn display(&self, bus: u32) -> FakeDisplay {
            self.bench().displays[&bus].clone()
        }

        /// The writes since the last call, by bus. Displays are written at once, so
        /// only each display's own writes keep their order.
        pub(crate) fn writes(&self) -> Vec<(u32, u32)> {
            let mut writes = std::mem::take(&mut self.bench().writes);
            writes.sort_by_key(|&(bus, _)| bus);
            writes
        }

        fn answer(&self, bus: u32) -> Result<std::sync::MutexGuard<'_, Bench>> {
            let mut bench = self.bench();
            let Some(display) = bench.displays.get_mut(&bus) else {
                bail!("Bus /dev/i2c-{bus} does not exist.");
            };
            ensure!(!display.silent, "DDC communication failed for i2c-{bus}");
            if display.dropped > 0 {
                display.dropped -= 1;
                bail!("VCP 10 ERR");
            }
            Ok(bench)
        }
    }

    impl DdcTool for FakeDdc {
        fn edid(&self, _: &Detected) -> Option<Vec<u8>> {
            self.bench().edid.clone()
        }

        fn detect(&self, timeout: Duration) -> Result<String> {
            let mut bench = self.bench();
            bench.detect_timeouts.push(timeout);
            thread::sleep(bench.detect_delay);
            ensure!(!bench.detect_fails, "ddcutil detect failed");
            Ok(bench.detect.clone().unwrap_or_default())
        }

        fn read_brightness(&self, bus: u32, mode: DdcMode) -> Result<String> {
            self.bench().read_modes.push(mode);
            ensure!(
                mode == DdcMode::Direct || !self.bench().direct_only,
                "probe failed"
            );
            let mut bench = self.answer(bus)?;
            bench.reads += 1;
            let display = &bench.displays[&bus];
            Ok(format!("VCP 10 C {} {}\n", display.value, display.max))
        }

        fn write_brightness(&self, bus: u32, value: u32, mode: DdcMode) -> Result<()> {
            self.bench().write_modes.push(mode);
            ensure!(
                mode == DdcMode::Direct || !self.bench().direct_only,
                "probe failed"
            );
            let mut bench = self.answer(bus)?;
            bench.writes.push((bus, value));
            let display = bench.displays.get_mut(&bus).unwrap();
            if !display.ignores_writes {
                display.value = value;
            }
            Ok(())
        }
    }

    pub(crate) const QUICK: Retry = Retry {
        attempts: 5,
        window: Duration::from_secs(5),
        pause: Duration::ZERO,
    };

    #[test]
    fn detection_finds_each_external_display_by_bus() {
        assert_eq!(
            parse_detect(DETECTED),
            [
                Detected {
                    bus: 9,
                    name: "LU28R55 (i2c-9)".into(),
                    connector: Some("card1-HDMI-A-1".into()),
                    monitor: Some("SAM:LU28R55:HCPN101032".into()),
                    valid: true
                },
                Detected {
                    bus: 13,
                    name: "MPG 274U E16M (i2c-13)".into(),
                    connector: Some("card1-DP-3".into()),
                    monitor: Some("MSI:MPG 274U E16M:CF0H235800411".into()),
                    valid: true
                },
            ]
        );
    }

    #[test]
    fn detection_keeps_unconfirmed_displays_and_skips_what_ddc_cannot_reach() {
        let output = "Error detecting VCP version using VCP feature xDF: EIO
Invalid display
   I2C bus:          /dev/i2c-9
   DRM connector:    card1-HDMI-A-1
   EDID synopsis:
      Mfg id:               SAM
   DDC communication failed

Invalid display
   I2C bus:          /dev/i2c-4
   DRM connector:    card0-eDP-1
   DDC communication failed

Invalid display
   I2C bus:          /dev/i2c-11
   DRM connector:    card1-DP-2
   DDC communication failed

Phantom display
   I2C bus:          /dev/i2c-6
   DRM connector:    card1-DP-1

Display 1
   USB bus:device:   1.3
   Monitor:          ACME:USB:1

Display 2
   I2C bus:          /dev/i2c-13
   Monitor:          ::

Display 3
   I2C bus:          /dev/i2c-9
   Monitor:          SAM:LU28R55:HCPN101032

Display 4
   I2C bus:          /dev/i2c-x

Display x
   I2C bus:          /dev/i2c-20
";
        assert_eq!(
            parse_detect(output),
            [
                // The model comes from the confirmed block for the same bus.
                Detected {
                    bus: 9,
                    name: "LU28R55 (i2c-9)".into(),
                    connector: Some("card1-HDMI-A-1".into()),
                    monitor: Some("SAM:LU28R55:HCPN101032".into()),
                    valid: true
                },
                Detected {
                    bus: 11,
                    name: "display on i2c-11".into(),
                    connector: Some("card1-DP-2".into()),
                    monitor: None,
                    valid: false
                },
                Detected {
                    bus: 13,
                    name: "display on i2c-13".into(),
                    connector: None,
                    monitor: None,
                    valid: true
                },
            ]
        );
        assert!(parse_detect("").is_empty());
        assert!(parse_detect("No displays found.\n").is_empty());
    }

    #[test]
    fn detection_skips_lvds_and_dsi_builtin_panels_like_edp() {
        let output = "Invalid display
   I2C bus:          /dev/i2c-4
   DRM connector:    card0-LVDS-1
   DDC communication failed

Invalid display
   I2C bus:          /dev/i2c-5
   DRM connector:    card0-DSI-1
   DDC communication failed

Invalid display
   I2C bus:          /dev/i2c-6
   DRM connector:    card0-eDP-2
   DDC communication failed

Display 1
   I2C bus:          /dev/i2c-9
   DRM connector:    card1-HDMI-A-1
   Monitor:          SAM:LU28R55:HCPN101032
";
        assert_eq!(
            parse_detect(output),
            [Detected {
                bus: 9,
                name: "LU28R55 (i2c-9)".into(),
                connector: Some("card1-HDMI-A-1".into()),
                monitor: Some("SAM:LU28R55:HCPN101032".into()),
                valid: true
            }]
        );
    }

    #[test]
    fn brightness_reads_take_the_current_and_maximum_values() {
        assert_eq!(parse_brightness("VCP 10 C 63 100\n").unwrap(), (63, 100));
        assert_eq!(
            parse_brightness(
                "busno=9. Monitor apparently returns -EIO for unsupported features.\nVCP 10 C 0 255"
            )
            .unwrap(),
            (0, 255)
        );
        for output in [
            "",
            "DDC communication failed for monitor on bus /dev/i2c-9",
            "VCP 10 C 101 100",
            "VCP 10 C 5 0",
            "VCP 10 C -5 100",
            "VCP 10 C 50",
            "VCP 10 SNC x01",
            "VCP 12 C 50 100",
        ] {
            assert!(parse_brightness(output).is_err(), "{output:?}");
        }
        let error = parse_brightness("VCP 10 ERR").unwrap_err().to_string();
        assert!(error.contains("VCP 10 ERR"), "{error}");
        let error = parse_brightness(&"x".repeat(5000)).unwrap_err().to_string();
        assert!(error.len() < 700, "{error}");
    }

    #[test]
    fn retries_stop_after_the_attempts_or_the_window() {
        let mut tries = 0;
        QUICK
            .run(DdcMode::Normal, |_| {
                tries += 1;
                ensure!(tries == 3, "dropped");
                Ok(tries)
            })
            .unwrap();
        tries = 0;
        let error = QUICK
            .run(DdcMode::Normal, |_| -> Result<()> {
                tries += 1;
                bail!("dropped")
            })
            .unwrap_err();
        assert_eq!(tries, 5);
        assert!(format!("{error:#}").contains("after 5 tries"), "{error:#}");
        // A slow failure uses up the window, so it is not tried again.
        let slow = Retry {
            window: Duration::from_millis(50),
            ..QUICK
        };
        tries = 0;
        let error = slow
            .run(DdcMode::Normal, |_| -> Result<()> {
                tries += 1;
                thread::sleep(Duration::from_millis(60));
                bail!("timed out")
            })
            .unwrap_err();
        assert_eq!(tries, 1);
        assert_eq!(error.to_string(), "timed out");
    }

    #[test]
    fn calls_run_at_once_and_keep_their_order() {
        let started = Instant::now();
        let results = each_at_once(&[3_u64, 1, 2], |delay| {
            thread::sleep(Duration::from_millis(100 * delay));
            *delay
        });
        assert_eq!(results, [3, 1, 2]);
        assert!(
            started.elapsed() < Duration::from_millis(550),
            "ran in turn"
        );
    }

    #[test]
    fn discovery_reads_through_dropped_requests_and_needs_one_display() {
        let tool = FakeDdc::with(&[
            (
                9,
                FakeDisplay {
                    dropped: 2,
                    ..FakeDisplay::new(100, 100)
                },
            ),
            (13, FakeDisplay::new(63, 100)),
        ]);
        let mut displays = DdcDisplays::discover(tool.clone(), QUICK).unwrap();
        let (captured, failure) = displays.capture();
        assert!(failure.is_none());
        let levels: Vec<_> = captured
            .iter()
            .map(|display| (display.key, display.level, display.max))
            .collect();
        assert_eq!(levels, [(9, 1.0, 100), (13, 0.63, 100)]);

        let silent = FakeDdc::with(&[(
            9,
            FakeDisplay {
                silent: true,
                ..FakeDisplay::new(50, 100)
            },
        )]);
        let error = DdcDisplays::discover(silent, QUICK).err().unwrap();
        assert!(format!("{error:#}").contains("i2c-9"), "{error:#}");
        assert!(DdcDisplays::discover(FakeDdc::with(&[]), QUICK).is_err());
        let missing = FakeDdc::default();
        missing.bench().detect_fails = true;
        assert!(DdcDisplays::discover(missing, QUICK).is_err());
    }

    #[test]
    fn capture_retries_a_dropped_read_directly_then_returns_to_normal() {
        let tool = FakeDdc::with(&[(
            9,
            FakeDisplay {
                dropped: 2,
                ..FakeDisplay::new(40, 100)
            },
        )]);
        DdcDisplays::discover(tool.clone(), QUICK).unwrap();
        assert_eq!(
            tool.bench().read_modes,
            [DdcMode::Normal, DdcMode::Direct, DdcMode::Normal]
        );
    }

    #[test]
    fn direct_only_display_fades_and_verifies_its_restore() {
        assert!(DdcMode::Normal.options().is_empty());
        assert_eq!(
            DdcMode::Direct.options(),
            [
                "--skip-ddc-checks",
                "--disable-dynamic-sleep",
                "--sleep-multiplier=2"
            ]
        );
        let tool = FakeDdc::with(&[(9, FakeDisplay::new(40, 100))]);
        tool.bench().direct_only = true;
        let displays = DdcDisplays::discover(tool.clone(), QUICK).unwrap();
        for (value, restoring) in [(20, false), (40, true)] {
            displays
                .write(&[DdcWrite {
                    key: 9,
                    value,
                    restoring,
                }])
                .pop()
                .unwrap()
                .unwrap();
            assert_eq!(tool.display(9).value, value);
        }
        assert_eq!(tool.bench().write_modes, [DdcMode::Direct; 2]);
        assert_eq!(
            tool.bench().read_modes,
            [DdcMode::Normal, DdcMode::Direct, DdcMode::Direct]
        );
    }

    #[test]
    fn unknown_direct_options_preserve_normal_attempts() {
        let mut normal = 0;
        let mut direct = 0;
        QUICK
            .run(DdcMode::Normal, |mode| {
                if mode == DdcMode::Direct {
                    direct += 1;
                    bail!("Unknown option --skip-ddc-checks");
                }
                normal += 1;
                ensure!(normal == QUICK.attempts, "dropped");
                Ok(())
            })
            .unwrap();
        assert_eq!(direct, 1);
    }

    #[test]
    fn serial_displays_share_one_scan_outside_the_write_retry_window() {
        let tool = FakeDdc::with(&[
            (9, FakeDisplay::new(80, 100)),
            (13, FakeDisplay::new(60, 100)),
        ]);
        let retry = Retry {
            window: Duration::from_millis(100),
            ..QUICK
        };
        let displays = DdcDisplays::discover(tool.clone(), retry).unwrap();
        let writes = [9, 13].map(|key| DdcWrite {
            key,
            value: 40,
            restoring: true,
        });
        tool.bench().displays.get_mut(&9).unwrap().dropped = 1;
        tool.bench().detect_delay = retry.window + Duration::from_millis(10);
        assert!(displays.write(&writes).iter().all(Result::is_ok));
        assert_eq!(tool.writes(), [(9, 40), (13, 40)]);
        assert_eq!(tool.bench().detect_timeouts, [process::TIMEOUT; 2]);
        tool.bench().detect_delay = Duration::ZERO;
        tool.bench().detect_fails = true;
        assert!(displays.write(&writes).iter().all(Result::is_err));
        assert!(tool.writes().is_empty());
        assert_eq!(tool.bench().detect_timeouts, [process::TIMEOUT; 3]);
    }

    #[test]
    fn a_failed_detection_keeps_known_buses_only_with_fresh_identity() {
        let tool = FakeDdc::with(&[(9, FakeDisplay::new(80, 100))]);
        let mut displays = DdcDisplays::discover(tool.clone(), QUICK).unwrap();
        tool.bench().detect_fails = true;
        assert!(
            displays.capture().0.is_empty(),
            "the cached serial may be stale"
        );
        tool.bench().edid = Some(vec![1; 128]);
        let (captured, failure) = displays.capture();
        assert_eq!(captured.len(), 1);
        assert!(failure.is_some());
        tool.bench().detect_timeouts.clear();
        displays
            .write(&[DdcWrite {
                key: 9,
                value: 40,
                restoring: false,
            }])
            .pop()
            .unwrap()
            .unwrap();
        assert!(tool.bench().detect_timeouts.is_empty());
    }

    #[test]
    fn swapping_the_monitor_on_a_bus_blocks_fade_and_restore_until_it_returns() {
        for edid in [false, true] {
            let tool = FakeDdc::with(&[(9, FakeDisplay::new(80, 100))]);
            if edid {
                tool.bench().edid = Some(vec![1; 128]);
            }
            let displays = DdcDisplays::discover(tool.clone(), QUICK).unwrap();
            let original = tool.bench().detect.clone().unwrap();
            tool.bench().detect = Some(original.replace(":SN", ":OTHER"));
            if edid {
                tool.bench().edid = Some(vec![2; 128]);
            }
            for restoring in [false, true] {
                let write = DdcWrite {
                    key: 9,
                    value: 40,
                    restoring,
                };
                assert!(displays.write(&[write]).pop().unwrap().is_err());
            }
            assert!(tool.bench().write_modes.is_empty());
            tool.bench().detect = Some(original);
            if edid {
                tool.bench().edid = Some(vec![1; 128]);
            }
            displays
                .write(&[DdcWrite {
                    key: 9,
                    value: 80,
                    restoring: true,
                }])
                .pop()
                .unwrap()
                .unwrap();
            assert_eq!(tool.writes(), [(9, 80)]);
        }
    }

    #[test]
    fn drm_identity_requires_a_valid_edid_and_a_route_to_the_bus() {
        let dir = tempfile::tempdir().unwrap();
        let display = &parse_detect(DETECTED)[0];
        let connector = dir.path().join("card1-HDMI-A-1");
        std::fs::create_dir(&connector).unwrap();
        let mut edid = vec![0; 128];
        edid[1..7].fill(255);
        std::fs::write(connector.join("edid"), &edid).unwrap();
        assert!(drm_edid(dir.path(), display).is_none());
        std::fs::create_dir(connector.join("i2c-9")).unwrap();
        assert_eq!(drm_edid(dir.path(), display), Some(edid));
        std::fs::write(connector.join("edid"), []).unwrap();
        assert!(drm_edid(dir.path(), display).is_none());
    }

    #[test]
    fn a_restore_reads_the_display_back_and_a_fade_step_does_not() {
        let tool = FakeDdc::with(&[(9, FakeDisplay::new(80, 100))]);
        let displays = DdcDisplays::discover(tool.clone(), QUICK).unwrap();
        let reads = tool.bench().reads;
        tool.bench().displays.get_mut(&9).unwrap().ignores_writes = true;
        let step = DdcWrite {
            key: 9,
            value: 40,
            restoring: false,
        };
        displays.write(&[step]).pop().unwrap().unwrap();
        assert_eq!(tool.bench().reads, reads);
        let restore = DdcWrite {
            key: 9,
            value: 40,
            restoring: true,
        };
        let error = displays
            .write(std::slice::from_ref(&restore))
            .pop()
            .unwrap()
            .unwrap_err();
        assert!(format!("{error:#}").contains("reads 80"), "{error:#}");
        assert!(format!("{error:#}").contains("Model 9"), "{error:#}");
        // Within one percent counts as restored.
        tool.bench().displays.get_mut(&9).unwrap().value = 41;
        displays.write(&[restore]).pop().unwrap().unwrap();
    }
}
