//! Session-only observations from verified public downloads. Never send probe traffic.
use super::GameSource;
use crate::download::{DownloadAttemptReport, DownloadFailureKind, DownloadSourceKind};
use std::sync::Mutex;
use std::time::{Duration, Instant};

const COOLDOWN: Duration = Duration::from_secs(45);
const GROUPS: [&str; 6] = [
    "https://resources.download.minecraft.net/",
    "https://libraries.minecraft.net/",
    "https://maven.neoforged.net/releases/",
    "https://maven.minecraftforge.net/",
    "https://piston-data.mojang.com/",
    "https://piston-meta.mojang.com/",
];
static STATS: [Mutex<Pair>; GROUPS.len()] = [const { Mutex::new(Pair::new()) }; GROUPS.len()];

#[derive(Clone, Copy, Default)]
struct Health {
    failures: u8,
    retry: Option<Instant>,
    elapsed: Option<f64>,
    ms_per_mib: Option<f64>,
    loss: f64,
}

fn ewma(previous: Option<f64>, sample: f64) -> f64 {
    previous.map_or(sample, |v| v * 0.75 + sample * 0.25)
}

impl Health {
    fn record(&mut self, a: &DownloadAttemptReport, now: Instant) {
        use DownloadFailureKind::*;
        match a.failure_kind {
            None => {
                self.failures = 0;
                self.retry = None;
                self.loss *= 0.75;
                let ms = a.elapsed_ms.max(1) as f64;
                if a.bytes < 128 * 1024 {
                    self.elapsed = Some(ewma(self.elapsed, ms));
                } else {
                    self.ms_per_mib = Some(ewma(self.ms_per_mib, ms * 1048576.0 / a.bytes as f64));
                }
            }
            Some(Timeout | Network | HttpStatus | HashMismatch | SizeMismatch) => {
                self.loss = ewma(Some(self.loss), 1.);
                self.failures = self.failures.saturating_add(1);
                self.retry = Some(
                    now + if self.failures >= 2 || a.failure_kind == Some(HashMismatch) {
                        COOLDOWN
                    } else {
                        Duration::from_secs(5)
                    },
                );
            }
            _ => {}
        }
    }
    fn cost(&self, bytes: u64) -> f64 {
        self.elapsed.unwrap_or(150.)
            + self.ms_per_mib.unwrap_or(200.) * bytes as f64 / 1048576.
            + self.loss * 3000.
            + f64::from(self.failures) * 500.
    }
}

struct Pair {
    sources: [Health; 2],
    count: u64,
}

impl Pair {
    const fn new() -> Self {
        Self {
            sources: [Health {
                failures: 0,
                retry: None,
                elapsed: None,
                ms_per_mib: None,
                loss: 0.,
            }; 2],
            count: 0,
        }
    }

    fn choose(
        &mut self,
        mode: GameSource,
        prefer: bool,
        bytes: u64,
        bulk: bool,
        now: Instant,
    ) -> bool {
        self.count = self.count.wrapping_add(1);
        let preferred = usize::from(mode == GameSource::Bmclapi || prefer);
        let other = 1 - preferred;
        // Only one worker gets a recovery probe. A failed primary always keeps
        // the alternative as a last resort, even when both are cooling down.
        for i in [preferred, other] {
            if self.sources[i].retry.is_some_and(|t| now >= t) {
                self.sources[i].retry = Some(now + COOLDOWN);
                return i == 1;
            }
        }
        let [official, mirror] = self.sources;
        if official.retry.is_some() || mirror.retry.is_some() {
            return mirror.retry < official.retry;
        }
        if mode == GameSource::Bmclapi || !bulk {
            return preferred == 1;
        }
        // Use separate objects from the existing bounded worker pool. Give a
        // faster source a larger share while continuing to observe both.
        if self.count <= 4 {
            return self.count.is_multiple_of(2) != prefer;
        }
        let a = official.cost(bytes);
        let b = mirror.cost(bytes);
        let share = (a / (a + b)).clamp(0.05, 0.95);
        ((self.count.wrapping_mul(37) % 100) as f64) < share * 100.
    }
}

fn group(url: &str) -> Option<usize> {
    GROUPS.iter().position(|u| url.starts_with(u))
}

pub(super) fn prefer_mirror(url: &str, mode: GameSource, prefer: bool, size: Option<u64>) -> bool {
    let Some(i) = group(url) else {
        return mode == GameSource::Bmclapi || prefer;
    };
    let bulk = i <= 3 && size.is_some() && !url.ends_with("-installer.jar");
    STATS[i].lock().unwrap_or_else(|e| e.into_inner()).choose(
        mode,
        prefer,
        size.unwrap_or_default(),
        bulk,
        Instant::now(),
    )
}

pub(super) fn record(url: &str, attempts: &[DownloadAttemptReport]) {
    if attempts.is_empty() {
        return;
    }
    let Some(i) = group(url) else { return };
    let mut pair = STATS[i].lock().unwrap_or_else(|e| e.into_inner());
    for a in attempts {
        let index = usize::from(a.source == DownloadSourceKind::Mirror);
        pair.sources[index].record(a, Instant::now());
    }
}

pub(super) fn reset() {
    for s in &STATS {
        *s.lock().unwrap_or_else(|e| e.into_inner()) = Pair::new();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn sample(failure_kind: Option<DownloadFailureKind>, elapsed_ms: u64) -> DownloadAttemptReport {
        DownloadAttemptReport {
            source: DownloadSourceKind::Official,
            url: String::new(),
            attempt: 1,
            bytes: 1048576,
            elapsed_ms,
            failure_kind,
            error: None,
            insecure_transport: false,
        }
    }
    #[test]
    fn shares_work_then_prefers_fast_path_and_reprobes() {
        let now = Instant::now();
        let mut pair = Pair::new();
        let choose = |p: &mut Pair, t| p.choose(GameSource::Auto, false, 1048576, true, t);
        assert!(!choose(&mut pair, now));
        assert!(choose(&mut pair, now));
        pair.sources[0].record(&sample(None, 1000), now);
        pair.sources[1].record(&sample(None, 25), now);
        let mirrors = (0..100).filter(|_| choose(&mut pair, now)).count();
        assert!((75..100).contains(&mirrors));
        for _ in 0..2 {
            pair.sources[1].record(&sample(Some(DownloadFailureKind::Timeout), 5000), now);
        }
        assert!((0..10).all(|_| !choose(&mut pair, now)));
        assert!(choose(&mut pair, now + COOLDOWN));
        assert!(!choose(&mut pair, now + COOLDOWN));
        pair.sources[1].record(&sample(None, 40), now + COOLDOWN);
        assert_eq!(pair.sources[1].retry, None);
        pair.sources[0].record(&sample(Some(DownloadFailureKind::Cancelled), 0), now);
        assert_eq!(pair.sources[0].failures, 0);
    }
}
