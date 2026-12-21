use super::*;
use crate::index::Stamp;
use anyhow::ensure;
use std::sync::Mutex;
use std::time::Instant;

#[derive(Clone, Copy, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default, deny_unknown_fields)]
pub struct Limits {
    pub max_downloads: usize,
    pub bandwidth_kib: u32,
}
impl Default for Limits {
    fn default() -> Self {
        Self {
            max_downloads: 8,
            bandwidth_kib: 0,
        }
    }
}
impl Limits {
    pub fn validate(self) -> Result<()> {
        ensure!(
            (1..=48).contains(&self.max_downloads),
            "maxDownloads must be 1..48"
        );
        ensure!(
            self.bandwidth_kib == 0 || self.bandwidth_kib >= 64,
            "bandwidthKib must be 0 or at least 64"
        );
        Ok(())
    }
}

struct Manifest {
    stamp: Option<Stamp>,
    etag: String,
    bytes: Vec<u8>,
}

pub(super) struct Traffic {
    limits: Limits,
    active: AtomicUsize,
    next: Mutex<Instant>,
    manifest: Mutex<Option<Arc<Manifest>>>,
}
struct Permit<'a>(&'a AtomicUsize);
impl Drop for Permit<'_> {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::Relaxed);
    }
}

impl Traffic {
    pub(super) fn new(limits: Limits) -> Result<Self> {
        limits.validate()?;
        Ok(Self {
            limits,
            active: AtomicUsize::new(0),
            next: Mutex::new(Instant::now()),
            manifest: Mutex::new(None),
        })
    }
    fn acquire(&self) -> Option<Permit<'_>> {
        self.active
            .fetch_update(Ordering::Relaxed, Ordering::Relaxed, |n| {
                (n < self.limits.max_downloads).then_some(n + 1)
            })
            .ok()?;
        Some(Permit(&self.active))
    }
    // Serialize only cache misses, never hold the lock while writing to a client.
    fn snapshot(&self, path: &Path) -> Result<Arc<Manifest>> {
        const MAX: u64 = 2 * 1024 * 1024;
        let mut slot = self.manifest.lock().unwrap_or_else(|e| e.into_inner());
        let file = File::open(path)?;
        let stamp = Stamp::read(&file);
        if let Some(current) = slot.as_ref()
            && stamp.is_some()
            && current.stamp == stamp
        {
            return Ok(Arc::clone(current));
        }
        let mut bytes = Vec::new();
        (&file).take(MAX + 1).read_to_end(&mut bytes)?;
        ensure!(
            bytes.len() as u64 <= MAX && stamp == Stamp::read(&file),
            "manifest oversized or changed while reading"
        );
        let etag = format!("\"{:x}\"", Sha256::digest(&bytes));
        let fresh = Arc::new(Manifest { stamp, etag, bytes });
        *slot = Some(Arc::clone(&fresh));
        Ok(fresh)
    }
    pub(super) fn manifest(
        &self,
        stream: &mut TcpStream,
        path: &Path,
        headers: &str,
        body: bool,
    ) -> Result<()> {
        let data = match self.snapshot(path) {
            Ok(m) => m,
            Err(_) => return send_error(stream, 500, "manifest unavailable", body),
        };
        let matched = headers
            .lines()
            .skip(1)
            .filter_map(|s| s.split_once(':'))
            .filter(|(k, _)| k.eq_ignore_ascii_case("if-none-match"))
            .flat_map(|(_, v)| v.split(','))
            .map(str::trim)
            .any(|tag| tag == "*" || tag.strip_prefix("W/").unwrap_or(tag) == data.etag);
        let (status, reason) = if matched {
            (304, "Not Modified")
        } else {
            (200, "OK")
        };
        write_headers(
            stream,
            status,
            reason,
            content_type(path),
            data.bytes.len() as u64,
            "no-cache",
            &[("ETag".into(), data.etag.clone())],
        )?;
        if body && !matched {
            stream.write_all(&data.bytes)?;
        }
        Ok(())
    }
    fn schedule(&self, n: usize, now: Instant) -> Instant {
        let mut next = self.next.lock().unwrap_or_else(|e| e.into_inner());
        let at = now.max(*next);
        *next =
            at + Duration::from_secs_f64(n as f64 / (self.limits.bandwidth_kib as f64 * 1024.0));
        at
    }
    pub(super) fn download(
        &self,
        stream: &mut TcpStream,
        path: &Path,
        mime: &str,
        cache: &str,
        body: bool,
    ) -> Result<()> {
        if !body {
            return send_file(stream, path, mime, cache, false);
        }
        let Some(_slot) = self.acquire() else {
            return send_response_extra(
                stream,
                503,
                "Service Unavailable",
                "text/plain",
                b"download slots busy",
                "no-store",
                &[("Retry-After".into(), "2".into())],
                true,
            );
        };
        let file = File::open(path)?;
        let length = file.metadata()?.len();
        write_headers(stream, 200, "OK", mime, length, cache, &[])?;
        let mut input = file.take(length);
        if self.limits.bandwidth_kib == 0 {
            std::io::copy(&mut input, stream)?;
        } else {
            // Bound each reservation to 1/32 s so a slow connection cannot monopolize the budget.
            let size = (u64::from(self.limits.bandwidth_kib) * 32).min(64 * 1024) as usize;
            let mut buffer = vec![0; size];
            loop {
                let n = input.read(&mut buffer)?;
                if n == 0 {
                    break;
                }
                let at = self.schedule(n, Instant::now());
                let delay = at.saturating_duration_since(Instant::now());
                if !delay.is_zero() {
                    thread::sleep(delay)
                }
                stream.write_all(&buffer[..n])?;
            }
        }
        ensure!(input.limit() == 0, "download file truncated");
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn concurrent_reads_share_one_manifest_and_replace_on_publish() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("manifest.json");
        fs::write(&path, b"one")?;
        let t = Traffic::new(Default::default())?;
        let first = t.snapshot(&path)?;
        thread::scope(|scope| {
            for _ in 0..12 {
                scope.spawn(|| assert!(Arc::ptr_eq(&first, &t.snapshot(&path).unwrap())));
            }
        });
        crate::admin::atomic(&path, |f| Ok(f.write_all(b"two!")?))?;
        assert_ne!(first.etag, t.snapshot(&path)?.etag);
        Ok(())
    }
    #[test]
    fn shared_budget_and_permit_release() -> Result<()> {
        let t = Traffic::new(Limits {
            max_downloads: 1,
            bandwidth_kib: 128,
        })?;
        let p = t.acquire().unwrap();
        assert!(t.acquire().is_none());
        drop(p);
        assert!(t.acquire().is_some());
        let now = Instant::now();
        assert_eq!(t.schedule(65536, now), now);
        assert_eq!(t.schedule(65536, now), now + Duration::from_millis(500));
        assert_eq!(t.schedule(10, now), now + Duration::from_secs(1));
        assert!(
            Traffic::new(Limits {
                max_downloads: 49,
                ..Default::default()
            })
            .is_err()
        );
        Ok(())
    }
}
