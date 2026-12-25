//! Runs whole 45-minute timers, ticking every 250 ms like the app, against devices that only
//! remember their level. `../engine-blood` does exactly the same work.

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime};

use nightcap::engine::{Clock, ClockReading, Command, Engine, TimerState};
use nightcap::platform::{Backends, Brightness, Power, Volume};
use nightcap::settings::{EndAction, Settings};

struct Level {
    now: f32,
    writes: u64,
    sum: f64,
}

#[derive(Clone)]
struct Device(Arc<Mutex<Level>>);

impl Device {
    fn new() -> Self {
        Self(Arc::new(Mutex::new(Level {
            now: 0.8,
            writes: 0,
            sum: 0.0,
        })))
    }

    fn read(&self) -> f32 {
        self.0.lock().unwrap().now
    }

    fn write(&self, level: f32) {
        let mut held = self.0.lock().unwrap();
        held.now = level;
        held.writes += 1;
        held.sum += f64::from(level);
    }
}

impl Brightness for Device {
    fn get(&mut self) -> anyhow::Result<f32> {
        Ok(self.read())
    }
    fn set(&mut self, level: f32) -> anyhow::Result<()> {
        self.write(level);
        Ok(())
    }
    fn restore(&mut self, level: f32) -> anyhow::Result<()> {
        self.write(level);
        Ok(())
    }
}

impl Volume for Device {
    fn get(&mut self) -> anyhow::Result<f32> {
        Ok(self.read())
    }
    fn set(&mut self, level: f32) -> anyhow::Result<()> {
        self.write(level);
        Ok(())
    }
}

struct NoPower;

impl Power for NoPower {
    fn perform(&mut self, _action: EndAction) -> anyhow::Result<()> {
        Ok(())
    }
}

#[derive(Clone)]
struct PretendClock(Arc<AtomicU64>);

impl Clock for PretendClock {
    fn now(&self) -> ClockReading {
        let passed = Duration::from_nanos(self.0.load(Ordering::SeqCst));
        ClockReading {
            monotonic: passed,
            wall: SystemTime::UNIX_EPOCH + Duration::from_secs(1_700_000_000) + passed,
        }
    }
}

fn main() {
    let runs: u64 = std::env::var("RUNS")
        .unwrap_or_else(|_| "200".into())
        .parse()
        .ok()
        .filter(|&runs| runs > 0)
        .unwrap_or_else(|| {
            eprintln!("RUNS must be a positive integer");
            std::process::exit(2);
        });
    let (screen, speaker) = (Device::new(), Device::new());
    let clock = PretendClock(Arc::new(AtomicU64::new(0)));
    let backends = Backends {
        brightness: Some(Box::new(screen.clone())),
        volume: Some(Box::new(speaker.clone())),
        power: Box::new(NoPower),
        hibernate_supported: false,
    };
    let mut engine = Engine::new(Settings::default(), backends, clock.clone());
    let mut ticks = 0u64;
    let began = Instant::now();
    for _ in 0..runs {
        engine.command(Command::Start {
            duration: Duration::from_secs(45 * 60),
        });
        while engine.snapshot().state == TimerState::Running {
            clock.0.fetch_add(250_000_000, Ordering::SeqCst);
            engine.tick();
            ticks += 1;
        }
        engine.command(Command::Cancel);
    }
    let took = began.elapsed();
    let (a, b) = (screen.0.lock().unwrap(), speaker.0.lock().unwrap());
    println!(
        "ticks {ticks} writes {} sum {} ns_per_tick {}",
        a.writes + b.writes,
        (a.sum + b.sum).round(),
        took.as_nanos() as f64 / ticks as f64
    );
}
