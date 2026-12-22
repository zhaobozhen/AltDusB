//! USB uses its own controller, supervisor and isolated ADB worker.
//! Each FunctionFS session is one process, so closing it also releases blocked I/O.
mod auth;
mod configfs;
mod functionfs;
mod lifecycle;
mod manager;
mod monitor;
mod transport;

pub(crate) use manager::Manager;
pub use manager::managed;

use crate::{
    config::{DATA_DIR, Host, MAX_STREAMS},
    protocol::CHUNK,
    unix::{
        daemon,
        ipc::{self, Message, Request, ServiceStart},
        ksu, services, store,
    },
};
use anyhow::{Result, bail, ensure};
pub use lifecycle::guard;
use std::{
    fs::File,
    io::{self, Read, Write},
    os::{
        fd::{AsRawFd, OwnedFd},
        unix::net::UnixStream,
    },
    path::Path,
    process::Child,
    thread,
    time::{Duration, Instant},
};
use transport::transfer;
pub use transport::worker;
const SESSION: u64 = 1;
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Lifetime {
    Runtime,
    Boot,
}

impl Lifetime {
    fn check_boot(self, completed: &str) -> Result<()> {
        if self == Self::Boot {
            ensure!(matches!(completed, "" | "0"), "boot window closed");
        }
        Ok(())
    }
}

// USB follows local authorization and native debugging, not network reachability.
// Only an explicit boot-only session can precede Android's settings service.
struct Policy {
    lifetime: Lifetime,
    monitor: Option<ksu::NativeMonitor>,
}

impl Policy {
    fn new(lifetime: Lifetime) -> Result<Self> {
        lifetime.check_boot(&ksu::property("sys.boot_completed")?)?;
        let monitor = if lifetime == Lifetime::Runtime {
            let monitor = ksu::NativeMonitor::start()?;
            monitor.wait_first_check()?;
            Some(monitor)
        } else {
            None
        };
        Ok(Self { lifetime, monitor })
    }

    fn check(&self, peer: Option<&str>) -> Result<(Vec<Host>, bool)> {
        self.lifetime
            .check_boot(&ksu::property("sys.boot_completed")?)?;
        if let Some(reason) = ksu::native_properties()? {
            bail!("{reason}")
        }
        if let Some(monitor) = &self.monitor {
            if let (Some(reason), _) = monitor.status(false) {
                bail!("{reason}")
            }
        } else if let Some(reason) = ksu::native_processes()? {
            bail!("{reason}")
        }
        authorize(Path::new(DATA_DIR), peer)
    }
}

fn authorize(path: &Path, peer: Option<&str>) -> Result<(Vec<Host>, bool)> {
    let (config, hosts) = store::usb_snapshot(path)?;
    if let Some(fp) = peer {
        ensure!(
            hosts.iter().any(|h| h.fingerprint == fp),
            "USB authorization revoked"
        );
    }
    Ok((hosts, config.private_pts))
}

fn validate_service(name: &str) -> Result<()> {
    if name == "sync:" {
        return Ok(());
    }
    if name.starts_with("localabstract:") {
        crate::unix::network::unix_address(name)?;
        return Ok(());
    }
    // adb forward opens a destination on device loopback. Never bind a listener.
    if let Some(port) = name.strip_prefix("tcp:") {
        ensure!(port.bytes().all(|b| b.is_ascii_digit()), "invalid TCP port");
        return super::transport::validate_endpoint(name, false);
    }
    ensure!(
        name.starts_with("shell:") || name.starts_with("shell,") || name.starts_with("exec:"),
        "USB service unavailable"
    );
    services::ShellArgs::parse(name)?;
    Ok(())
}

struct Supervisor {
    policy: Policy,
    worker: Child,
    children: Vec<Child>,
    peer: Option<String>,
    private_pts: bool,
}

// On USB disconnect the worker can exit between try_wait and poll. Unix
// seqpacket sockets report both POLLIN and POLLHUP for EOF. Never dispatch
// requests from a departed peer or interpret its EOF as a truncated packet.
fn request_ready(events: libc::c_short) -> Result<bool> {
    ensure!(
        events & (libc::POLLERR | libc::POLLNVAL) == 0,
        "USB IPC poll failed"
    );
    Ok(events & libc::POLLHUP == 0 && events & libc::POLLIN != 0)
}

impl Drop for Supervisor {
    fn drop(&mut self) {
        let _ = self.worker.kill();
        let _ = self.worker.wait();
        for c in &mut self.children {
            if matches!(c.try_wait(), Ok(None)) {
                unsafe {
                    libc::kill(-(c.id() as i32), libc::SIGTERM);
                }
            }
        }
    }
}
impl Supervisor {
    fn check(&mut self) -> Result<()> {
        self.private_pts = self.policy.check(self.peer.as_deref())?.1;
        Ok(())
    }
    fn request(&mut self, request: Request) -> Result<(String, Vec<OwnedFd>)> {
        match request {
            Request::Authenticated {
                transport: SESSION,
                fingerprint,
            } if self.peer.is_none() => {
                self.peer = Some(fingerprint);
                if let Err(e) = self.check() {
                    self.peer = None;
                    return Err(e);
                }
                eprintln!("USB host verified");
                println!("verified");
            }
            Request::Spawn {
                transport: SESSION,
                name,
            } if self.peer.is_some() => {
                ensure!(
                    self.children.len() < MAX_STREAMS + 16,
                    "service limit reached"
                );
                validate_service(&name)?;
                self.check()?;
                let (child, data) = daemon::launch_service(ServiceStart {
                    name,
                    root: false,
                    private_pts: self.private_pts,
                    test: false,
                    bind: false,
                })?;
                let id = child.id().to_string();
                self.children.push(child);
                return Ok((id, vec![data]));
            }
            Request::CloseService {
                transport: SESSION,
                service,
            } => {
                if let Some(c) = self.children.iter_mut().find(|c| c.id() == service)
                    && c.try_wait()?.is_none()
                {
                    unsafe {
                        libc::kill(-(c.id() as i32), libc::SIGTERM);
                    }
                }
            }
            _ => bail!("unsupported USB request"),
        }
        Ok((String::new(), vec![]))
    }
    fn supervise(&mut self, control: OwnedFd) -> Result<()> {
        let mut tick = Instant::now();
        let start = tick;
        loop {
            if let Some(status) = self.worker.try_wait()? {
                ensure!(status.success(), "USB worker exited: {status}");
                return Ok(());
            }
            self.children
                .retain_mut(|c| !matches!(c.try_wait(), Ok(Some(_))));
            if tick.elapsed() >= Duration::from_millis(500) {
                self.check()?;
                ensure!(
                    self.peer.is_some() || start.elapsed() < Duration::from_secs(10),
                    "USB authentication timeout"
                );
                tick = Instant::now();
            }
            let fd = control.as_raw_fd();
            let mut pfd = libc::pollfd {
                fd,
                events: libc::POLLIN,
                revents: 0,
            };
            if unsafe { libc::poll(&mut pfd, 1, 100) } < 0 {
                return Err(io::Error::last_os_error().into());
            }
            if pfd.revents == 0 {
                continue;
            }
            if !request_ready(pfd.revents)? {
                // Allow the kernel to publish the worker's exit status. A live
                // worker closing its control channel must not stall cleanup.
                for _ in 0..20 {
                    if let Some(status) = self.worker.try_wait()? {
                        ensure!(status.success(), "USB worker exited: {status}");
                        return Ok(());
                    }
                    thread::sleep(Duration::from_millis(5));
                }
                bail!("USB worker closed IPC before exiting");
            }
            let (Message::Request { id, request }, fds) = ipc::receive::<Message>(fd)? else {
                bail!("unexpected USB message")
            };
            ensure!(fds.is_empty(), "unexpected descriptors");
            let (ok, message, fds) = match self.request(request) {
                Ok((msg, fds)) => (true, msg, fds),
                Err(e) => (false, e.to_string(), vec![]),
            };
            ipc::send(
                fd,
                &Message::Reply { id, ok, message },
                &fds.iter().map(AsRawFd::as_raw_fd).collect::<Vec<_>>(),
            )?;
        }
    }
}

pub fn run(lifetime: Lifetime, early: bool) -> Result<()> {
    ksu::check()?;
    let policy = Policy::new(lifetime)?;
    policy.check(None)?;
    let stage = if early {
        configfs::Stage::Early
    } else {
        configfs::Stage::Live
    };
    let (mut endpoints, _mount_handle) = functionfs::Endpoints::private(stage.instance())?;
    println!("ready");
    endpoints.wait(|| policy.check(None).map(|_| ()))?;
    let functionfs::Endpoints {
        control: _control,
        mut rx,
        mut tx,
    } = endpoints;
    let (hosts, private_pts) = policy.check(None)?;
    let (parent, child) = ipc::pair()?;
    let (mut writer, input) = UnixStream::pair()?;
    let (reader, output) = ipc::pair()?;
    let mut supervisor = Supervisor {
        policy,
        worker: ipc::spawn("usb-worker", child.as_raw_fd())?,
        children: vec![],
        peer: None,
        private_pts,
    };
    drop(child);
    ipc::send(
        parent.as_raw_fd(),
        &hosts,
        &[input.as_raw_fd(), output.as_raw_fd()],
    )?;
    drop(input);
    drop(output);
    // A zero-length OUT transfer terminates some host writes. It is not EOF.
    thread::spawn(move || {
        let mut buf = vec![0; CHUNK];
        while let Ok(n) = rx.read(&mut buf) {
            if n > 0 && writer.write_all(&buf[..n]).is_err() {
                break;
            }
        }
    });
    thread::spawn(move || {
        let mut reader = File::from(reader);
        let mut buf = vec![0; CHUNK];
        while let Ok(n) = reader.read(&mut buf) {
            if n == 0 || transfer(&mut tx, &buf[..n]).is_err() {
                break;
            }
        }
    });
    supervisor.supervise(parent)
}

#[cfg(test)]
mod tests {
    use super::auth::{AUTH, verify};
    use super::*;
    use crate::config::{Backend, Config};
    use crate::{crypto, protocol::Packet};
    use base64::{Engine, engine::general_purpose::STANDARD};
    use std::fs;
    use std::os::unix::fs::{PermissionsExt, symlink};

    #[test]
    fn usb_forward_accepts_loopback_tcp_and_abstract_sockets() {
        for name in [
            "tcp:1",
            "tcp:12969",
            "tcp:65535",
            "localabstract:test",
            "shell:id",
            "exec:id",
            "sync:",
        ] {
            validate_service(name).unwrap();
        }
        for name in [
            "tcp:",
            "tcp:0",
            "tcp:65536",
            "tcp:+1",
            "tcp:80:example.org",
            "tcp:12969;tcp:80",
            "localabstract:",
            "localfilesystem:/tmp/socket",
            "root:",
            "reverse:forward:tcp:0;tcp:80",
        ] {
            assert!(validate_service(name).is_err(), "{name}");
        }
    }

    #[test]
    fn worker_disconnect_is_not_a_truncated_request() {
        let (parent, worker) = ipc::pair().unwrap();
        let mut poll = libc::pollfd {
            fd: parent.as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        };
        ipc::send(worker.as_raw_fd(), &Message::Ready, &[]).unwrap();
        assert_eq!(unsafe { libc::poll(&mut poll, 1, 1000) }, 1);
        assert!(request_ready(poll.revents).unwrap());
        ipc::receive::<Message>(parent.as_raw_fd()).unwrap();
        drop(worker);
        assert_eq!(unsafe { libc::poll(&mut poll, 1, 1000) }, 1);
        assert!(!request_ready(poll.revents).unwrap());
        assert!(!request_ready(libc::POLLIN | libc::POLLHUP).unwrap());
        assert!(request_ready(libc::POLLERR).is_err());
    }

    #[test]
    fn boot_window_is_explicit_and_closes_on_completion() {
        for value in ["", "0"] {
            Lifetime::Boot.check_boot(value).unwrap();
        }
        for value in ["1", "unknown"] {
            assert!(Lifetime::Boot.check_boot(value).is_err());
        }
        Lifetime::Runtime.check_boot("1").unwrap();
    }

    fn host(tag: u8) -> Host {
        let mut raw = vec![0u8; 524];
        raw[0] = 64;
        raw[8..264].fill(0xff);
        raw[9] = tag;
        raw[520..].copy_from_slice(&65537u32.to_le_bytes());
        let public_key = STANDARD.encode(raw);
        Host {
            fingerprint: crypto::host_key(&public_key).unwrap().0,
            public_key,
            name: String::new(),
            paired_at: 0,
            last_connected: None,
        }
    }

    #[test]
    fn offline_snapshot_needs_no_daemon_and_tracks_atomic_changes() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        fs::set_permissions(dir, fs::Permissions::from_mode(0o700)).unwrap();
        let config = dir.join("config.json");
        let hosts = dir.join("hosts.json");
        let mut cfg = Config {
            backend: Backend::Vsock,
            private_pts: true,
            ..Config::default()
        };
        assert!(authorize(dir, None).is_err());
        store::atomic(&config, &cfg).unwrap();
        assert!(authorize(dir, None).is_err());
        let a = host(1);
        let b = host(2);
        let fp = Some(a.fingerprint.as_str());
        store::atomic(&hosts, &[&a, &b]).unwrap();
        assert!(authorize(dir, fp).unwrap().1);
        assert_eq!(fs::read_dir(dir).unwrap().count(), 2);
        store::atomic(&hosts, &[&b]).unwrap();
        assert!(authorize(dir, fp).is_err());
        cfg.enabled = false;
        store::atomic(&config, &cfg).unwrap();
        assert!(authorize(dir, None).is_err());
        cfg.enabled = true;
        store::atomic(&config, &cfg).unwrap();
        store::atomic(&hosts, &Vec::<Host>::new()).unwrap();
        assert!(authorize(dir, None).is_err());
        let mut invalid = b;
        invalid.fingerprint = a.fingerprint.clone();
        store::atomic(&hosts, &[invalid]).unwrap();
        assert!(authorize(dir, None).is_err());
    }

    #[test]
    fn usb_never_repairs_or_follows_untrusted_state() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        fs::set_permissions(dir, fs::Permissions::from_mode(0o700)).unwrap();
        let hosts = dir.join("hosts.json");
        store::atomic(&dir.join("config.json"), &Config::default()).unwrap();
        store::atomic(&dir.join("other"), &[host(1)]).unwrap();
        symlink("other", &hosts).unwrap();
        assert!(authorize(dir, None).is_err());
        fs::remove_file(&hosts).unwrap();
        fs::rename(dir.join("other"), &hosts).unwrap();
        fs::set_permissions(&hosts, fs::Permissions::from_mode(0o644)).unwrap();
        assert!(authorize(dir, None).is_err());
        assert_eq!(
            fs::metadata(&hosts).unwrap().permissions().mode() & 0o777,
            0o644
        );
    }
    #[test]
    fn usb_requires_a_signature_from_a_known_host() {
        let token = [1; 20];
        let mut raw = vec![0u8; 524];
        raw[0] = 64;
        raw[8..264].fill(0xff);
        raw[520..].copy_from_slice(&65537u32.to_le_bytes());
        let hosts = [Host {
            fingerprint: String::new(),
            public_key: STANDARD.encode(raw),
            name: String::new(),
            paired_at: 0,
            last_connected: None,
        }];
        for (kind, size) in [(2, 255), (2, 256), (2, 257), (3, 256)] {
            assert!(verify(&hosts, &token, &Packet::new(AUTH, kind, 0, vec![0; size])).is_err());
        }
    }
}
