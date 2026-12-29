use super::*;
use std::{
    fs,
    path::{Path, PathBuf},
    process::{Child, ChildStdin, Command, Stdio},
    sync::mpsc,
};

// Rust owns every child directly. No shell, grandchildren or inherited TLS key log.
fn hidden(program: &Path, dir: &Path) -> Command {
    let mut cmd = Command::new(program);
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(0x0800_0000);
    }
    cmd.current_dir(dir)
        .env_remove("SSLKEYLOGFILE")
        .env_remove("OPENSSL_CONF")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    cmd
}

struct ChildGuard(Child);
impl Drop for ChildGuard {
    fn drop(&mut self) {
        if !matches!(self.0.try_wait(), Ok(Some(_))) {
            let _ = self.0.kill();
        }
        let reaped = self.0.wait().is_ok();
        if !thread::panicking() {
            assert!(reaped, "fixture child cleanup");
        }
    }
}

fn certificates(dir: &Path) {
    let git = Path::new("C:/Program Files/Git/mingw64/bin/openssl.exe");
    let exe = if cfg!(windows) && git.is_file() {
        git
    } else {
        Path::new("openssl")
    };
    let run = |args: &[&str]| {
        let mut child = ChildGuard(
            hidden(exe, dir)
                .args(args)
                .spawn()
                .expect("OpenSSL 3 required"),
        );
        wait_for(|| child.0.try_wait().unwrap().is_some());
        assert!(
            child.0.wait().unwrap().success(),
            "OpenSSL certificate setup failed"
        );
    };
    for ca in ["root", "other"] {
        run(&[
            "req",
            "-new",
            "-x509",
            "-newkey",
            "ec",
            "-pkeyopt",
            "ec_paramgen_curve:prime256v1",
            "-noenc",
            "-days",
            "1",
            "-sha256",
            "-subj",
            &format!("/CN=Moss synthetic {ca}"),
            "-addext",
            "basicConstraints=critical,CA:TRUE,pathlen:0",
            "-addext",
            "keyUsage=critical,keyCertSign,cRLSign",
            "-keyout",
            &format!("{ca}.key"),
            "-out",
            &format!("{ca}.pem"),
        ]);
    }
    run(&[
        "req",
        "-new",
        "-newkey",
        "ec",
        "-pkeyopt",
        "ec_paramgen_curve:prime256v1",
        "-noenc",
        "-subj",
        "/CN=synthetic.invalid",
        "-keyout",
        "leaf.key",
        "-out",
        "leaf.csr",
    ]);
    for (name, ca, ip) in [
        ("valid", "root", "127.0.0.1"),
        ("unknown", "other", "127.0.0.1"),
        ("wrong", "root", "127.0.0.2"),
    ] {
        fs::write(
            dir.join("leaf.ext"),
            format!(
                "basicConstraints=critical,CA:FALSE
keyUsage=critical,digitalSignature
extendedKeyUsage=serverAuth
subjectAltName=IP:{ip},DNS:{ip}
"
            ),
        )
        .unwrap();
        run(&[
            "x509",
            "-req",
            "-in",
            "leaf.csr",
            "-CA",
            &format!("{ca}.pem"),
            "-CAkey",
            &format!("{ca}.key"),
            "-days",
            "1",
            "-sha256",
            "-extfile",
            "leaf.ext",
            "-out",
            &format!("{name}.pem"),
        ]);
    }
}

#[derive(serde::Deserialize, Debug, Clone, Copy, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub(super) struct Counts {
    pub port: u16,
    pub connections: u32,
    pub http: u32,
    pub get: u32,
    pub post: u32,
    pub delete: u32,
    pub channel: u32,
    pub manifest: u32,
    pub presentation: u32,
    pub bearer: u32,
    pub redirected: u32,
    pub denied: u32,
    pub invalid: u32,
    pub redirects: u32,
}

pub(super) struct Control {
    input: ChildStdin,
    rx: mpsc::Receiver<Counts>,
    pub origin: String,
}
impl Control {
    pub fn mode(&mut self, mode: &str) -> Counts {
        writeln!(self.input, "{mode}").unwrap();
        let counts = self.rx.recv_timeout(LIMIT).expect("fixture counters");
        assert_eq!(counts.redirected, 0, "unexpected redirect connection");
        assert_eq!(
            counts.bearer,
            counts.delete + counts.presentation + counts.channel + counts.manifest
        );
        counts
    }
    pub fn paused(&self) -> Counts {
        self.rx.recv_timeout(LIMIT).expect("manifest pause")
    }
    pub fn stats(&mut self) -> Counts {
        self.mode("stats")
    }
}

// These guards stay on the test thread, outside the bounded IPC worker.
pub(super) struct Front {
    _child: ChildGuard,
    _materials: tempfile::TempDir,
}
impl Front {
    pub fn start(port: u16, trust: &mut transport::TestHttps) -> (Self, Control) {
        let materials = tempfile::tempdir().unwrap();
        let dir = materials.path();
        certificates(dir);
        let script = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("../tools/player-https-test/loopback.py");
        let mut child = ChildGuard(
            hidden(Path::new("python"), dir)
                .args(["-I", "-B"])
                .arg(script)
                .arg(port.to_string())
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .spawn()
                .expect("Python 3 with ssl required"),
        );
        let input = child.0.stdin.take().unwrap();
        let out = child.0.stdout.take().unwrap();
        let (tx, rx) = mpsc::channel();
        thread::spawn(move || {
            for line in BufReader::new(out.take(65536))
                .lines()
                .map_while(Result::ok)
            {
                let Ok(counts) = serde_json::from_str::<Counts>(&line) else {
                    break;
                };
                if tx.send(counts).is_err() {
                    break;
                }
            }
        });
        let ready = rx
            .recv_timeout(LIMIT)
            .expect("Python TLS fixture unavailable");
        trust.bind(ready.port, &fs::read(dir.join("root.pem")).unwrap());
        let origin = format!("https://127.0.0.1:{}", ready.port);
        (
            Self {
                _child: child,
                _materials: materials,
            },
            Control { input, rx, origin },
        )
    }
}
