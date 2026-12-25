//! macOS controls. Hibernate deliberately means sleep: macOS has no public,
//! user-level hibernate request. Shutdown may request Automation permission.

use std::{
    ffi::{CStr, c_void},
    process::Command,
    ptr::{self, NonNull},
};

use anyhow::{Context, Result, ensure};
use libc::{RTLD_LAZY, RTLD_LOCAL, dlclose, dlerror, dlopen, dlsym};

use super::{
    Backends, Brightness, PercentOutput, PercentVolume, Power, Volume,
    display_group::{CapturedDisplay, DisplayDriver, DisplayGroup, DisplayWrite},
    normalized, process,
};
use crate::settings::EndAction;

type GetBrightness = unsafe extern "C" fn(u32, *mut f32) -> i32;
type SetBrightness = unsafe extern "C" fn(u32, f32) -> i32;

/// macOS takes a continuous level, so native values count millionths of full brightness.
const LEVEL_STEPS: u32 = 1_000_000;

fn step_level(value: u32) -> f32 {
    (f64::from(value) / f64::from(LEVEL_STEPS)) as f32
}

fn captured_display(key: u32, level: f32) -> Result<CapturedDisplay<u32>> {
    Ok(CapturedDisplay {
        key,
        level: normalized(level)?,
        min: 0,
        max: LEVEL_STEPS,
    })
}

struct DynamicLibrary(NonNull<c_void>);

// SAFETY: Darwin's dynamic-loader handles have no thread affinity. This guard
// has unique ownership, and all symbol calls finish before it is dropped.
unsafe impl Send for DynamicLibrary {}

fn loader_error() -> String {
    // SAFETY: dlerror returns thread-local, NUL-terminated text valid until the
    // next dynamic-loader call; copy it immediately on this calling thread.
    let error = unsafe { dlerror() };
    if error.is_null() {
        "unknown dynamic-loader error".into()
    } else {
        // SAFETY: `error` is non-null and points to `dlerror`'s NUL-terminated buffer.
        unsafe { CStr::from_ptr(error) }
            .to_string_lossy()
            .into_owned()
    }
}

impl DynamicLibrary {
    fn symbol(&self, name: &CStr) -> Result<*mut c_void> {
        // SAFETY: this guard owns a live dlopen handle; name is NUL-terminated.
        let symbol = unsafe { dlsym(self.0.as_ptr(), name.as_ptr()) };
        ensure!(
            !symbol.is_null(),
            "loading {}: {}",
            name.to_string_lossy(),
            loader_error()
        );
        Ok(symbol)
    }
}

impl Drop for DynamicLibrary {
    fn drop(&mut self) {
        // SAFETY: close our unique handle after the associated pointers are unused.
        let _ = unsafe { dlclose(self.0.as_ptr()) };
    }
}

struct DisplayBrightness {
    // Keep the dlopen handle alive until the function pointers are no longer used.
    _library: DynamicLibrary,
    get: GetBrightness,
    set: SetBrightness,
    current_display: unsafe extern "C" fn() -> u32,
}

impl DisplayBrightness {
    fn open() -> Result<Self> {
        // SAFETY: the absolute OS framework path and symbol signatures are fixed.
        unsafe {
            let handle = dlopen(
                c"/System/Library/PrivateFrameworks/DisplayServices.framework/DisplayServices"
                    .as_ptr(),
                RTLD_LAZY | RTLD_LOCAL,
            );
            let library = DynamicLibrary(
                NonNull::new(handle)
                    .with_context(|| format!("loading DisplayServices: {}", loader_error()))?,
            );
            let get = std::mem::transmute::<*mut c_void, GetBrightness>(
                library.symbol(c"DisplayServicesGetBrightness")?,
            );
            let set = std::mem::transmute::<*mut c_void, SetBrightness>(
                library.symbol(c"DisplayServicesSetBrightness")?,
            );
            Ok(Self {
                _library: library,
                get,
                set,
                current_display: CGMainDisplayID,
            })
        }
    }
}

impl DisplayDriver for DisplayBrightness {
    type Key = u32;

    fn capture(&mut self) -> Result<Vec<CapturedDisplay<u32>>> {
        let mut level = 0.0;
        // SAFETY: the selector has the CoreGraphics signature and no thread affinity.
        let display = unsafe { (self.current_display)() };
        status(
            // SAFETY: framework is alive and level is a valid output pointer.
            unsafe { (self.get)(display, &mut level) },
            "reading display brightness",
        )?;
        Ok(vec![captured_display(display, level)?])
    }

    fn write(&mut self, writes: &[DisplayWrite<u32>]) -> Vec<Result<()>> {
        writes
            .iter()
            .map(|write| {
                // SAFETY: framework is alive and the display ID came from CoreGraphics.
                status(
                    unsafe { (self.set)(write.key, step_level(write.value)) },
                    "setting display brightness",
                )
            })
            .collect()
    }
}

#[link(name = "CoreGraphics", kind = "framework")]
unsafe extern "C" {
    fn CGMainDisplayID() -> u32;
    #[cfg(target_arch = "x86_64")]
    fn CGDisplayIOServicePort(display: u32) -> u32;
}

// The deprecated display service port exists on Intel only, not Apple Silicon.
#[cfg(target_arch = "x86_64")]
mod intel {
    use super::*;
    use core_foundation::{base::TCFType, string::CFString};

    #[link(name = "IOKit", kind = "framework")]
    unsafe extern "C" {
        fn IODisplayGetFloatParameter(
            service: u32,
            options: u32,
            name: *const c_void,
            value: *mut f32,
        ) -> i32;
        fn IODisplaySetFloatParameter(
            service: u32,
            options: u32,
            name: *const c_void,
            value: f32,
        ) -> i32;
    }

    pub struct IoBrightness;

    impl DisplayDriver for IoBrightness {
        type Key = u32;

        fn capture(&mut self) -> Result<Vec<CapturedDisplay<u32>>> {
            let key = CFString::new("brightness");
            let mut level = 0.0;
            // SAFETY: CoreGraphics supplies the borrowed IOKit display service port.
            let service = unsafe { CGDisplayIOServicePort(CGMainDisplayID()) };
            status(
                // SAFETY: the borrowed service port and CFString remain valid during the call.
                unsafe {
                    IODisplayGetFloatParameter(
                        service,
                        0,
                        key.as_concrete_TypeRef().cast(),
                        &mut level,
                    )
                },
                "reading IODisplay brightness",
            )?;
            Ok(vec![captured_display(service, level)?])
        }

        fn write(&mut self, writes: &[DisplayWrite<u32>]) -> Vec<Result<()>> {
            let key = CFString::new("brightness");
            writes
                .iter()
                .map(|write| {
                    // SAFETY: same service port/key lifetime as capture; the level is finite.
                    status(
                        unsafe {
                            IODisplaySetFloatParameter(
                                write.key,
                                0,
                                key.as_concrete_TypeRef().cast(),
                                step_level(write.value),
                            )
                        },
                        "setting IODisplay brightness",
                    )
                })
                .collect()
        }
    }
}

#[repr(C)]
struct AudioAddress {
    selector: u32,
    scope: u32,
    element: u32,
}

const OUTPUT_VOLUME: AudioAddress = AudioAddress {
    // VirtualMainVolume and the old VirtualMasterVolume are both 'vmvc'.
    selector: u32::from_be_bytes(*b"vmvc"),
    scope: u32::from_be_bytes(*b"outp"),
    element: 0,
};

#[link(name = "CoreAudio", kind = "framework")]
unsafe extern "C" {
    fn AudioObjectGetPropertyData(
        object: u32,
        address: *const AudioAddress,
        qualifier_size: u32,
        qualifier: *const c_void,
        size: *mut u32,
        data: *mut c_void,
    ) -> i32;
    fn AudioObjectSetPropertyData(
        object: u32,
        address: *const AudioAddress,
        qualifier_size: u32,
        qualifier: *const c_void,
        size: u32,
        data: *const c_void,
    ) -> i32;
    fn AudioObjectHasProperty(object: u32, address: *const AudioAddress) -> u8;
    fn AudioObjectIsPropertySettable(
        object: u32,
        address: *const AudioAddress,
        settable: *mut u8,
    ) -> i32;
}

// Older HAL implementations expose virtual volume through AudioHardwareService.
#[link(name = "AudioToolbox", kind = "framework")]
unsafe extern "C" {
    fn AudioHardwareServiceHasProperty(object: u32, address: *const AudioAddress) -> u8;
    fn AudioHardwareServiceIsPropertySettable(
        object: u32,
        address: *const AudioAddress,
        settable: *mut u8,
    ) -> i32;
    fn AudioHardwareServiceGetPropertyData(
        object: u32,
        address: *const AudioAddress,
        qualifier_size: u32,
        qualifier: *const c_void,
        size: *mut u32,
        data: *mut c_void,
    ) -> i32;
    fn AudioHardwareServiceSetPropertyData(
        object: u32,
        address: *const AudioAddress,
        qualifier_size: u32,
        qualifier: *const c_void,
        size: u32,
        data: *const c_void,
    ) -> i32;
}

fn output_device() -> Result<u32> {
    let address = AudioAddress {
        selector: u32::from_be_bytes(*b"dOut"),
        scope: u32::from_be_bytes(*b"glob"),
        element: 0,
    };
    let mut device = 0u32;
    let mut size = size_of::<u32>() as u32;
    status(
        // SAFETY: audio system object is 1; output storage matches the property's type.
        unsafe {
            AudioObjectGetPropertyData(
                1,
                &address,
                0,
                ptr::null(),
                &mut size,
                (&mut device as *mut u32).cast(),
            )
        },
        "finding default audio output",
    )?;
    ensure!(
        size == size_of::<u32>() as u32 && device != 0,
        "no default audio output device"
    );
    Ok(device)
}

#[derive(Debug)]
struct VolumeUnavailable(&'static str);

impl std::fmt::Display for VolumeUnavailable {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(self.0)
    }
}

impl std::error::Error for VolumeUnavailable {}

// bool indicates the older AudioHardwareService interface is needed.
fn volume_device() -> Result<(u32, bool)> {
    let device = output_device()?;
    let mut settable = 0u8;
    // SAFETY: property address is valid, and Boolean is an unsigned byte on macOS.
    let service = unsafe {
        if AudioObjectHasProperty(device, &OUTPUT_VOLUME) != 0 {
            status(
                AudioObjectIsPropertySettable(device, &OUTPUT_VOLUME, &mut settable),
                "checking audio volume access",
            )?;
            false
        } else {
            if AudioHardwareServiceHasProperty(device, &OUTPUT_VOLUME) == 0 {
                return Err(
                    VolumeUnavailable("output device has no software volume control").into(),
                );
            }
            status(
                AudioHardwareServiceIsPropertySettable(device, &OUTPUT_VOLUME, &mut settable),
                "checking audio service volume access",
            )?;
            true
        }
    };
    if settable == 0 {
        return Err(VolumeUnavailable("output device volume is not settable").into());
    }
    Ok((device, service))
}

#[derive(Default)]
struct CoreAudioVolume {
    // Retain the device whose level was captured, even when the default output changes.
    captured: Option<(u32, bool)>,
}

impl Volume for CoreAudioVolume {
    fn get(&mut self) -> Result<f32> {
        let (device, service) = volume_device()?;
        let mut level = 0.0f32;
        let mut size = size_of::<f32>() as u32;
        let get = if service {
            AudioHardwareServiceGetPropertyData
        } else {
            AudioObjectGetPropertyData
        };
        // SAFETY: output buffer/size match the Float32 virtual volume property.
        let result = unsafe {
            get(
                device,
                &OUTPUT_VOLUME,
                0,
                ptr::null(),
                &mut size,
                (&mut level as *mut f32).cast(),
            )
        };
        status(result, "reading CoreAudio volume")?;
        ensure!(
            size == size_of::<f32>() as u32,
            "unexpected CoreAudio volume size"
        );
        let level = normalized(level)?;
        self.captured = Some((device, service));
        Ok(level)
    }

    fn set(&mut self, level: f32) -> Result<()> {
        let level = normalized(level)?;
        let (device, service) = self
            .captured
            .context("volume must be captured before writing")?;
        let set = if service {
            AudioHardwareServiceSetPropertyData
        } else {
            AudioObjectSetPropertyData
        };
        // SAFETY: input buffer and size match the Float32 property.
        let result = unsafe {
            set(
                device,
                &OUTPUT_VOLUME,
                0,
                ptr::null(),
                size_of::<f32>() as u32,
                (&level as *const f32).cast(),
            )
        };
        status(result, "setting CoreAudio volume")
    }
}

#[derive(Default)]
struct AppleScriptVolume {
    captured: Option<u32>,
}

impl PercentOutput for AppleScriptVolume {
    fn get(&mut self) -> Result<f32> {
        // Querying a device without software volume yields 'missing value', rejected below.
        let device = output_device()?;
        let level = parse_volume(&command(
            "/usr/bin/osascript",
            &["-e", "output volume of (get volume settings)"],
        )?)?;
        ensure!(
            output_device()? == device,
            "audio output changed while reading volume"
        );
        self.captured = Some(device);
        Ok(level)
    }

    fn ready(&mut self) -> Result<()> {
        ensure!(
            self.captured == Some(output_device()?),
            "audio output changed; waiting to restore the captured output"
        );
        Ok(())
    }

    fn write_percent(&mut self, percent: u8, _level: f32) -> Result<()> {
        command(
            "/usr/bin/osascript",
            &["-e", &format!("set volume output volume {percent}")],
        )?;
        Ok(())
    }
}

fn parse_volume(output: &str) -> Result<f32> {
    let percent: u8 = output
        .trim()
        .parse()
        .context("reading AppleScript volume percentage")?;
    ensure!(percent <= 100, "volume percentage is outside 0..100");
    Ok(f32::from(percent) / 100.0)
}

fn status(code: i32, operation: &str) -> Result<()> {
    ensure!(
        code == 0,
        "{operation}: OS status {code} (0x{:08x})",
        code as u32
    );
    Ok(())
}

fn command(program: &str, args: &[&str]) -> Result<String> {
    process::run(Command::new(program).args(args), process::TIMEOUT)
}

#[link(name = "IOKit", kind = "framework")]
unsafe extern "C" {
    fn IOPMFindPowerManagement(port: u32) -> u32;
    fn IOPMSleepSystem(connection: u32) -> i32;
    fn IOServiceClose(connection: u32) -> i32;
}

struct MacPower;

impl Power for MacPower {
    fn perform(&mut self, action: EndAction) -> Result<()> {
        if action == EndAction::Shutdown {
            // An unanswered Automation prompt would otherwise hold the timer for
            // AppleScript's two-minute event timeout.
            process::succeeds(
                Command::new("/usr/bin/osascript")
                    .args(["-e", "tell application \"System Events\" to shut down"]),
                process::POWER_TIMEOUT,
            )
            .context("requesting shutdown (System Events may require Automation permission)")?;
            return Ok(());
        }
        if action == EndAction::Hibernate {
            log::info!("macOS has no user-level hibernate request; requesting sleep instead");
        }
        // SAFETY: IOPM creates a connection, which is closed exactly once after use.
        let native = unsafe {
            let connection = IOPMFindPowerManagement(0);
            if connection == 0 {
                Err(anyhow::anyhow!(
                    "IOPMFindPowerManagement returned no connection"
                ))
            } else {
                let result = status(IOPMSleepSystem(connection), "requesting IOKit sleep");
                let _ = IOServiceClose(connection);
                result
            }
        };
        if let Err(error) = native {
            log::debug!("IOKit sleep unavailable: {error:#}; trying pmset");
            process::succeeds(
                Command::new("/usr/bin/pmset").arg("sleepnow"),
                process::POWER_TIMEOUT,
            )
            .with_context(|| format!("IOKit sleep failed: {error:#}; pmset fallback"))?;
        }
        Ok(())
    }
}

pub fn backends() -> Backends {
    let mut brightness: Option<Box<dyn Brightness>> = None;
    match DisplayBrightness::open() {
        Ok(mut driver) => match driver.capture() {
            Ok(_) => brightness = Some(Box::new(DisplayGroup::new(driver))),
            Err(error) => log::debug!("DisplayServices brightness unavailable: {error:#}"),
        },
        Err(error) => log::debug!("DisplayServices unavailable: {error:#}"),
    }
    #[cfg(target_arch = "x86_64")]
    if brightness.is_none() {
        let mut driver = intel::IoBrightness;
        if driver.capture().is_ok() {
            brightness = Some(Box::new(DisplayGroup::new(driver)));
        }
    }
    let mut native = CoreAudioVolume::default();
    let volume: Option<Box<dyn Volume>> = match native.get() {
        Ok(_) => Some(Box::new(native)),
        Err(error) => {
            log::debug!("CoreAudio volume unavailable: {error:#}");
            // A known read-only device must not be falsely advertised via AppleScript.
            if error.is::<VolumeUnavailable>() {
                None
            } else {
                let mut fallback = PercentVolume::new(AppleScriptVolume::default());
                fallback
                    .get()
                    .ok()
                    .map(|_| Box::new(fallback) as Box<dyn Volume>)
            }
        }
    };
    Backends {
        brightness,
        volume,
        power: Box::new(MacPower),
        hibernate_supported: false,
    }
}

/// Owns the workspace block observer and unregisters it before releasing its token.
/// The callback only queues a command; hardware restoration stays on the engine.
pub struct WakeObserver {
    center: objc2::rc::Retained<objc2_foundation::NSNotificationCenter>,
    token:
        objc2::rc::Retained<objc2::runtime::ProtocolObject<dyn objc2_foundation::NSObjectProtocol>>,
}

impl WakeObserver {
    pub fn new(engine: crate::engine::EngineHandle) -> Self {
        use block2::RcBlock;
        use objc2_app_kit::{NSWorkspace, NSWorkspaceDidWakeNotification};
        let center = NSWorkspace::sharedWorkspace().notificationCenter();
        let block = RcBlock::new(move |_| {
            let _ = engine.send(crate::engine::Command::SystemWoke);
        });
        // SAFETY: no object filter or operation queue, and the captured engine
        // handle is Send + Sync. NotificationCenter copies and retains the block.
        let token = unsafe {
            center.addObserverForName_object_queue_usingBlock(
                Some(NSWorkspaceDidWakeNotification),
                None,
                None,
                &block,
            )
        };
        Self { center, token }
    }
}

impl Drop for WakeObserver {
    fn drop(&mut self) {
        // SAFETY: this exact live token came from this center's block registration.
        unsafe {
            self.center.removeObserver(self.token.as_ref());
        }
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use super::*;

    #[test]
    fn primary_display_switch_does_not_redirect_brightness_restoration() -> Result<()> {
        use std::sync::atomic::{AtomicU32, Ordering};
        static PRIMARY: AtomicU32 = AtomicU32::new(100);
        static WRITTEN: AtomicU32 = AtomicU32::new(0);
        unsafe extern "C" fn primary() -> u32 {
            PRIMARY.load(Ordering::Relaxed)
        }
        unsafe extern "C" fn read(_display: u32, level: *mut f32) -> i32 {
            // SAFETY: DisplayBrightness supplies a valid Float32 output pointer.
            unsafe {
                *level = 0.6;
            }
            0
        }
        unsafe extern "C" fn write(display: u32, _level: f32) -> i32 {
            WRITTEN.store(display, Ordering::Relaxed);
            0
        }
        let mut driver = DisplayBrightness::open()?;
        driver.current_display = primary;
        driver.get = read;
        driver.set = write;
        let mut backend = DisplayGroup::new(driver);
        let original = backend.get()?;
        PRIMARY.store(200, Ordering::Relaxed);
        backend.set(0.3)?;
        assert_eq!(WRITTEN.swap(0, Ordering::Relaxed), 100);
        backend.restore(original)?;
        ensure!(
            WRITTEN.load(Ordering::Relaxed) == 100,
            "restoration wrote to the new primary display"
        );
        // A later fade captures the newly selected display.
        backend.get()?;
        backend.set(0.3)?;
        ensure!(
            WRITTEN.load(Ordering::Relaxed) == 200,
            "a new fade did not capture the new display"
        );
        Ok(())
    }

    fn select_output(device: u32) -> Result<()> {
        let address = AudioAddress {
            selector: u32::from_be_bytes(*b"dOut"),
            scope: u32::from_be_bytes(*b"glob"),
            element: 0,
        };
        status(
            // SAFETY: the test supplies an existing audio object and a UInt32 buffer.
            unsafe {
                AudioObjectSetPropertyData(
                    1,
                    &address,
                    0,
                    ptr::null(),
                    4,
                    (&device as *const u32).cast(),
                )
            },
            "selecting test audio output",
        )?;
        for _ in 0..100 {
            if output_device()? == device {
                return Ok(());
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        anyhow::bail!("audio output did not change")
    }

    struct AudioRestore {
        output: u32,
        levels: BTreeMap<u32, f32>,
    }

    fn capture_level(
        levels: &mut BTreeMap<u32, f32>,
        device: u32,
        volume: &mut dyn Volume,
    ) -> Result<f32> {
        let level = volume.get()?;
        // The later AppleScript probe rounds the native level to a whole percent.
        levels.entry(device).or_insert(level);
        Ok(level)
    }

    #[test]
    fn audio_cleanup_keeps_the_first_level_per_output() -> Result<()> {
        let mut levels = BTreeMap::new();
        let (mut volume, device) = crate::platform::fake_percent_volume::volume(0.623);
        capture_level(&mut levels, 1, &mut volume)?;
        device.move_device(0.4);
        capture_level(&mut levels, 2, &mut volume)?;
        device.move_device(0.62);
        assert_eq!(capture_level(&mut levels, 1, &mut volume)?, 0.62);
        assert_eq!(levels, BTreeMap::from([(1, 0.623), (2, 0.4)]));
        Ok(())
    }

    impl Drop for AudioRestore {
        fn drop(&mut self) {
            for (&device, &level) in &self.levels {
                if select_output(device).is_ok() {
                    let mut volume = CoreAudioVolume::default();
                    if volume.get().is_ok() {
                        let _ = volume.restore(level);
                    }
                }
            }
            let _ = select_output(self.output);
        }
    }

    #[test]
    #[ignore = "temporarily switches real audio outputs; requires NIGHTCAP_QA_ALTERNATE_OUTPUT; run alone"]
    fn output_switch_does_not_redirect_fade_or_restoration() -> Result<()> {
        let alternate: u32 = std::env::var("NIGHTCAP_QA_ALTERNATE_OUTPUT")?.parse()?;
        let original = output_device()?;
        ensure!(alternate != original, "choose a different output");
        let mut restore = AudioRestore {
            output: original,
            levels: BTreeMap::new(),
        };
        for (native, mut captured) in [
            (
                true,
                Box::new(CoreAudioVolume::default()) as Box<dyn Volume>,
            ),
            (
                false,
                Box::new(PercentVolume::new(AppleScriptVolume::default())) as Box<dyn Volume>,
            ),
        ] {
            select_output(original)?;
            let baseline = capture_level(&mut restore.levels, original, captured.as_mut())?;
            select_output(alternate)?;
            let mut other = CoreAudioVolume::default();
            let other_baseline = capture_level(&mut restore.levels, alternate, &mut other)?;
            // Native restoration targets the captured device; the script fallback
            // must reject the changed route because it cannot address a device.
            for restoring in [false, true] {
                let result = if restoring {
                    captured.restore(baseline)
                } else {
                    captured.set(baseline)
                };
                ensure!(
                    result.is_ok() == native,
                    "unexpected switched-route result (restoring={restoring}): {result:?}"
                );
                let after = other.get()?;
                ensure!(
                    (after - other_baseline).abs() < 0.001,
                    "write changed the new output from {other_baseline} to {after}"
                );
            }
            select_output(original)?;
            captured.restore(baseline)?;
            println!(
                "native={native}: output {original} restored to {baseline}; output {alternate} unchanged at {other_baseline}"
            );
        }
        Ok(())
    }

    #[test]
    #[ignore = "reads real macOS hardware; sets only the existing volume; never requests power actions"]
    fn platform_probe() -> Result<()> {
        let mut native = CoreAudioVolume::default();
        println!("CoreAudio volume: {:?}", native.get());
        let mut script = AppleScriptVolume::default();
        println!("AppleScript volume: {:?}", script.get());
        let mut controls = backends();
        match controls.brightness.as_mut() {
            Some(brightness) => match brightness.get() {
                Ok(level) => println!("brightness: {level:.6}"),
                Err(error) if error.is::<crate::platform::AtMinimum>() => {
                    println!("brightness: at minimum")
                }
                Err(error) => return Err(error),
            },
            None => println!("brightness: unavailable (overlay)"),
        }
        match controls.volume.as_mut() {
            Some(volume) => {
                let current = volume.get()?;
                println!("volume before: {current:.6}");
                volume
                    .set(current)
                    .context("setting volume to its existing value")?;
                let after = volume.get()?;
                println!("volume after: {after:.6}");
                ensure!(
                    (current - after).abs() < 0.011,
                    "volume changed during probe"
                );
            }
            None => println!("volume: unavailable"),
        }
        Ok(())
    }

    #[test]
    fn applescript_volume_requires_a_valid_percentage() {
        assert_eq!(parse_volume("42\n").unwrap(), 0.42);
        for output in ["missing value", "", "101", "-1", "NaN"] {
            assert!(parse_volume(output).is_err(), "{output}");
        }
    }
}
