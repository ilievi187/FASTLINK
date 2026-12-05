use std::io::Read;
use std::os::unix::fs::OpenOptionsExt;
use std::path::Path;
use std::process::{Command, Stdio};
use std::sync::mpsc::{self, Receiver, TryRecvError};
use std::time::{Duration, Instant};

use eframe::egui;

use crate::chat::Chat;
use crate::workers::SshOptions;

const MAX_CONFIG: u64 = 65_536;
const MAX_HOSTS: usize = 32;
const MAX_PROBE_OUTPUT: u64 = 4096;
const PROBE: &str = r#"exec /bin/sh -c '
printf "FASTLINK_SSH_V1\n"
printf "os=%s\n" "$(uname -s 2>/dev/null)"
printf "arch=%s\n" "$(uname -m 2>/dev/null)"
printf "cpu=%s\n" "$(getconf _NPROCESSORS_ONLN 2>/dev/null)"
printf "ram_kib=%s\n" "$(awk "/^MemAvailable:/{print \$2;exit}" /proc/meminfo 2>/dev/null)"
gpu=0
largest=0
available=
for node in /sys/class/drm/card[0-9]*/device; do
  [ -r "$node/vendor" ] || continue
  gpu=$((gpu+1))
  [ -r "$node/mem_info_vram_total" ] && [ -r "$node/mem_info_vram_used" ] || continue
  read -r total < "$node/mem_info_vram_total" || continue
  read -r used < "$node/mem_info_vram_used" || continue
  case "$total$used" in *[!0-9]*) continue;; esac
  [ -n "$total" ] && [ -n "$used" ] && [ "${#total}" -le 14 ] && [ "${#used}" -le 14 ] || continue
  if [ "$total" -gt "$largest" ] && [ "$used" -le "$total" ]; then
    largest="$total"
    available="$((total-used))"
  fi
done
printf "drm_devices=%s\n" "$gpu"
printf "vram_total=%s\n" "$largest"
printf "vram_free=%s\n" "$available"
PATH="$HOME/.local/bin:$PATH"; export PATH
if command -v ggml-rpc-server >/dev/null 2>&1 || [ -x "$HOME/.local/fastlink/workers/llama-b12521/ggml-rpc-server" ]; then printf "rpc=yes\n"; else printf "rpc=no\n"; fi
'"#;

#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct Endpoint {
    label: String,
    host: String,
    user: String,
    port: u16,
}

impl Endpoint {
    fn new(label: &str, host: &str, user: &str, port: u16) -> Option<Self> {
        (valid_identifier(label, 253)
            && valid_identifier(host, 253)
            && valid_identifier(user, 64)
            && port != 0)
            .then(|| Self {
                label: label.into(),
                host: host.into(),
                user: user.into(),
                port,
            })
    }

    fn login(&self) -> String {
        format!("{}@{}", self.user, self.host)
    }

    fn worker_line(&self) -> String {
        format!("{} {} 50052 CPU", self.login(), self.port)
    }
}

fn valid_identifier(s: &str, bound: usize) -> bool {
    !s.is_empty()
        && s.len() <= bound
        && s.as_bytes()[0].is_ascii_alphanumeric()
        && s.bytes()
            .all(|c| c.is_ascii_alphanumeric() || b"._-".contains(&c))
}

#[derive(Default)]
struct HostBlock<'a> {
    names: Vec<&'a str>,
    host: Option<&'a str>,
    user: Option<&'a str>,
    port: Option<&'a str>,
    complex_route: bool,
}

impl<'a> HostBlock<'a> {
    fn insert(self, rows: &mut Vec<Endpoint>, fallback_user: &str) {
        if self.complex_route {
            return;
        }
        let Some(port) = self.port.unwrap_or("22").parse::<u16>().ok() else {
            return;
        };
        for alias in self.names {
            if rows.len() >= MAX_HOSTS {
                break;
            }
            if let Some(row) = Endpoint::new(
                alias,
                self.host.unwrap_or(alias),
                self.user.unwrap_or(fallback_user),
                port,
            ) {
                if !rows
                    .iter()
                    .any(|r| r.label.eq_ignore_ascii_case(&row.label))
                {
                    rows.push(row);
                }
            }
        }
    }
}

fn parse_config(input: &str, fallback_user: &str) -> Vec<Endpoint> {
    let mut rows = Vec::new();
    let mut block = HostBlock::default();
    for line in input.lines() {
        let line = line.split('#').next().unwrap_or("").trim();
        let Some(separator) = line.find(|c: char| c.is_ascii_whitespace() || c == '=') else {
            continue;
        };
        let key = line[..separator].to_ascii_lowercase();
        let value =
            line[separator..].trim_start_matches(|c: char| c.is_ascii_whitespace() || c == '=');
        match key.as_str() {
            "host" => {
                std::mem::take(&mut block).insert(&mut rows, fallback_user);
                if !value
                    .split_whitespace()
                    .any(|s| s.contains(['*', '?', '!']))
                {
                    block.names.extend(value.split_whitespace().take(MAX_HOSTS));
                }
            }
            "match" => {
                std::mem::take(&mut block).insert(&mut rows, fallback_user);
            }
            "hostname" => {
                block.host.get_or_insert(value.trim());
            }
            "user" => {
                block.user.get_or_insert(value.trim());
            }
            "port" => {
                block.port.get_or_insert(value.trim());
            }
            "proxyjump" | "proxycommand" | "hostkeyalias" | "remotecommand" => {
                if !value.eq_ignore_ascii_case("none") {
                    block.complex_route = true;
                }
            }
            _ => {}
        }
    }
    block.insert(&mut rows, fallback_user);
    rows
}

fn read_candidates(home: &Path, fallback_user: &str) -> Result<Vec<Endpoint>, String> {
    let path = home.join(".ssh/config");
    let file = match std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NONBLOCK)
        .open(path)
    {
        Ok(file) => file,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(_) => {
            return Err("Cannot read the local SSH config; use the manual fields below.".into())
        }
    };
    if !file.metadata().map(|m| m.is_file()).unwrap_or(false) {
        return Err("The local SSH config is not a regular file.".into());
    }
    let mut contents = String::new();
    file.take(MAX_CONFIG + 1)
        .read_to_string(&mut contents)
        .map_err(|_| "Cannot read the local SSH config as UTF-8.")?;
    if contents.len() as u64 > MAX_CONFIG {
        return Err("The local SSH config exceeds 64 KiB; use the manual fields.".into());
    }
    Ok(parse_config(&contents, fallback_user))
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct Report {
    os: String,
    arch: String,
    cpu: Option<u32>,
    ram_kib: Option<u64>,
    drm_devices: Option<u16>,
    vram: Option<(u64, u64)>,
    rpc_present: bool,
}

fn parse_report(raw: &str) -> Result<Report, String> {
    let invalid = || {
        "SSH responded, but this host did not return the Linux-style capability report.".to_string()
    };
    let mut lines = raw.lines();
    if lines.next() != Some("FASTLINK_SSH_V1") {
        return Err(invalid());
    }
    let field = |line: Option<&str>, prefix: &str| {
        line.and_then(|v| v.strip_prefix(prefix))
            .map(str::to_owned)
            .ok_or_else(invalid)
    };
    let os = field(lines.next(), "os=")?;
    let arch = field(lines.next(), "arch=")?;
    if !valid_identifier(&os, 32) || !valid_identifier(&arch, 32) {
        return Err(invalid());
    }
    let cpu = field(lines.next(), "cpu=")?
        .parse::<u32>()
        .ok()
        .filter(|v| (1..=65536).contains(v));
    let ram_kib = field(lines.next(), "ram_kib=")?
        .parse::<u64>()
        .ok()
        .filter(|v| *v <= (1 << 42));
    let drm_devices = field(lines.next(), "drm_devices=")?
        .parse::<u16>()
        .ok()
        .filter(|v| *v <= 1024);
    let total = field(lines.next(), "vram_total=")?.parse::<u64>().ok();
    let free = field(lines.next(), "vram_free=")?.parse::<u64>().ok();
    let vram = total
        .zip(free)
        .filter(|(total, free)| *total > 0 && *total <= 1 << 50 && free <= total);
    let rpc_present = match field(lines.next(), "rpc=")?.as_str() {
        "yes" => true,
        "no" => false,
        _ => return Err(invalid()),
    };
    if lines.next().is_some() {
        return Err(invalid());
    }
    Ok(Report {
        os,
        arch,
        cpu,
        ram_kib,
        drm_devices,
        vram,
        rpc_present,
    })
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum RemoteAction {
    Read,
    Install,
}

fn ssh_args(endpoint: &Endpoint, options: &SshOptions, action: RemoteAction) -> Vec<String> {
    let mut args: Vec<String> = [
        "-F",
        "/dev/null",
        "-T",
        "-o",
        "BatchMode=yes",
        "-o",
        "StrictHostKeyChecking=yes",
        "-o",
        "UpdateHostKeys=no",
        "-o",
        "ConnectTimeout=5",
        "-o",
        "ConnectionAttempts=1",
        "-o",
        "ClearAllForwardings=yes",
        "-o",
        "ForwardAgent=no",
        "-o",
        "ControlMaster=no",
        "-o",
        "ControlPath=none",
    ]
    .into_iter()
    .map(str::to_owned)
    .collect();
    if action == RemoteAction::Read {
        args.push("-n".into());
    }
    if let Some(path) = &options.identity_file {
        args.extend([
            "-i".into(),
            path.clone(),
            "-o".into(),
            "IdentitiesOnly=yes".into(),
        ]);
    }
    if let Some(path) = &options.known_hosts {
        args.extend([
            "-o".into(),
            format!("UserKnownHostsFile={path}"),
            "-o".into(),
            "GlobalKnownHostsFile=none".into(),
        ]);
    }
    args.extend([
        "-p".into(),
        endpoint.port.to_string(),
        "--".into(),
        endpoint.login(),
        match action {
            RemoteAction::Read => PROBE,
            RemoteAction::Install => crate::worker_install::WORKER_INSTALL_COMMAND,
        }
        .into(),
    ]);
    args
}

fn run_ssh(
    endpoint: &Endpoint,
    options: &SshOptions,
    action: RemoteAction,
) -> Result<String, String> {
    let mut child = Command::new("ssh")
        .args(ssh_args(endpoint, options, action))
        .stdin(if action == RemoteAction::Read {
            Stdio::null()
        } else {
            Stdio::piped()
        })
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|_| "Could not start OpenSSH; check that ssh is installed.")?;
    if action == RemoteAction::Install {
        use std::io::Write;
        let mut input = child.stdin.take().expect("piped installer input");
        std::thread::spawn(move || {
            let _ = input.write_all(crate::worker_install::WORKER_INSTALL_SCRIPT.as_bytes());
        });
    }
    let read = |pipe: Box<dyn Read + Send>| {
        std::thread::spawn(move || {
            let mut bytes = Vec::new();
            pipe.take(MAX_PROBE_OUTPUT + 1)
                .read_to_end(&mut bytes)
                .map(|_| bytes)
        })
    };
    let stdout = read(Box::new(child.stdout.take().expect("piped stdout")));
    let stderr = read(Box::new(child.stderr.take().expect("piped stderr")));
    let deadline =
        Instant::now() + Duration::from_secs(if action == RemoteAction::Read { 8 } else { 110 });
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) if Instant::now() < deadline => std::thread::sleep(Duration::from_millis(20)),
            _ => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(if action == RemoteAction::Read {
                    "SSH verification timed out or returned too much data."
                } else {
                    "The installation did not finish in time. Recheck the machine before retrying."
                }
                .into());
            }
        }
    };
    let bytes = |b: std::thread::JoinHandle<std::io::Result<Vec<u8>>>| {
        b.join()
            .ok()
            .and_then(Result::ok)
            .filter(|value| value.len() as u64 <= MAX_PROBE_OUTPUT)
            .ok_or_else(|| "SSH verification returned invalid or excessive output.".to_string())
    };
    let output = bytes(stdout)?;
    let error = String::from_utf8_lossy(&bytes(stderr)?).to_ascii_lowercase();
    if !status.success() {
        let message = if error.contains("host key verification failed")
            || error.contains("remote host identification has changed")
            || error.contains("strict checking")
        {
            "Host key is missing or changed. Verify its fingerprint in OpenSSH first; FASTLINK does not accept it automatically."
        } else if error.contains("permission denied") {
            "SSH authentication failed. Try the normal SSH command or choose the correct key in Chat."
        } else if status.code() == Some(255) {
            "Unable to connect. Check the hostname, SSH port, and network."
        } else if action == RemoteAction::Install {
            "The worker package was not installed. Check Linux x86_64, free space, curl, tar, sha256sum, and access to the pinned release."
        } else {
            "SSH connected but the remote host could not run the POSIX capability check."
        };
        return Err(message.into());
    }
    String::from_utf8(output).map_err(|_| "SSH returned invalid text.".into())
}

fn probe(endpoint: &Endpoint, options: &SshOptions) -> Result<Report, String> {
    parse_report(&run_ssh(endpoint, options, RemoteAction::Read)?)
}

#[derive(Default)]
pub(crate) struct SshSetup {
    candidates: Vec<Endpoint>,
    host: String,
    user: String,
    port: String,
    selected: Option<Endpoint>,
    pending: Option<Receiver<Result<Report, String>>>,
    installing: bool,
    install_consent: bool,
    report: Option<Report>,
    status: String,
}

impl SshSetup {
    pub(crate) fn new() -> Self {
        Self {
            port: "22".into(),
            user: std::env::var("USER").unwrap_or_default(),
            ..Default::default()
        }
    }

    pub(crate) fn poll(&mut self) -> bool {
        let Some(pending) = self.pending.as_ref() else {
            return false;
        };
        match pending.try_recv() {
            Ok(result) => {
                self.pending = None;
                let installed = std::mem::take(&mut self.installing);
                match result {
                    Ok(report) => {
                        self.report = Some(report);
                        self.status = if installed {
                            "CPU worker runtime installed and verified. No worker or model was started."
                        } else {
                            "SSH verified. No worker or model was started."
                        }.into();
                    }
                    Err(message) => self.status = message,
                }
            }
            Err(TryRecvError::Disconnected) => {
                self.pending = None;
                self.installing = false;
                self.status =
                    "SSH action did not finish; check the machine before retrying.".into();
            }
            Err(TryRecvError::Empty) => {}
        }
        true
    }

    fn start(&mut self, endpoint: Endpoint, chat: &Chat) {
        if self.pending.is_some() {
            return;
        }
        self.selected = None;
        self.report = None;
        self.install_consent = false;
        let options = match chat.ssh_probe_options() {
            Ok(options) => options,
            Err(error) => {
                self.status = error;
                return;
            }
        };
        self.selected = Some(endpoint.clone());
        self.status = format!("Checking {}…", endpoint.label);
        let (sender, receiver) = mpsc::channel();
        if std::thread::Builder::new()
            .name("fastlink-ssh-probe".into())
            .spawn(move || {
                let _ = sender.send(probe(&endpoint, &options));
            })
            .is_ok()
        {
            self.pending = Some(receiver);
        } else {
            self.status = "Could not start the SSH verification worker.".into();
        }
    }

    fn install(&mut self, endpoint: Endpoint, chat: &Chat) {
        if self.pending.is_some() || !self.install_consent {
            return;
        }
        let allowed = self.selected.as_ref() == Some(&endpoint)
            && self
                .report
                .as_ref()
                .is_some_and(|r| r.os == "Linux" && r.arch == "x86_64" && !r.rpc_present);
        self.install_consent = false;
        if !allowed {
            self.status = "Recheck the selected Linux x86_64 machine before installing.".into();
            return;
        }
        let options = match chat.ssh_probe_options() {
            Ok(options) => options,
            Err(error) => {
                self.status = error;
                return;
            }
        };
        let (sender, receiver) = mpsc::channel();
        if std::thread::Builder::new().name("fastlink-worker-install".into()).spawn(move || {
            let result = run_ssh(&endpoint, &options, RemoteAction::Install).and_then(|output| {
                if !output.lines().any(|line| line == crate::worker_install::WORKER_INSTALL_SUCCESS) {
                    return Err("The remote installer did not confirm success. Recheck before retrying.".into());
                }
                let report = probe(&endpoint, &options)?;
                if report.rpc_present { Ok(report) }
                else { Err("Installer exited but FASTLINK could not find the worker; no model was started.".into()) }
            });
            let _ = sender.send(result);
        }).is_ok() {
            self.report = None;
            self.pending = Some(receiver);
            self.installing = true;
            self.status = "Downloading and verifying the pinned CPU worker on the selected machine…".into();
        } else {
            self.status = "Could not start the installation worker.".into();
        }
    }

    pub(crate) fn draw(&mut self, ui: &mut egui::Ui, chat: &mut Chat) -> bool {
        let mut show_chat = false;
        let mut install_target = None;
        egui::ScrollArea::vertical().show(ui, |ui| {
            ui.heading("SSH machines");
            ui.label("1. Find saved machines   2. Verify SSH   3. Add a worker");
            ui.small("Find reads literal aliases from ~/.ssh/config. It does not scan or connect to anything.");
            let idle = self.pending.is_none();
            if ui.add_enabled(idle, egui::Button::new("Find saved SSH machines")).clicked() {
                let result = std::env::var_os("HOME").ok_or_else(|| "Home directory not available.".to_string())
                    .and_then(|home| read_candidates(Path::new(&home), &std::env::var("USER").unwrap_or_default()));
                match result {
                    Ok(rows) => {
                        self.status = format!("{} saved machine(s) found. Select one to verify.", rows.len());
                        self.candidates = rows;
                    }
                    Err(error) => { self.candidates.clear(); self.status = error; }
                }
            }
            let mut action = None;
            for probe_row in &self.candidates {
                ui.horizontal(|ui| {
                    ui.label(format!("{}  ·  {}:{}", probe_row.label, probe_row.login(), probe_row.port));
                    if ui.add_enabled(idle, egui::Button::new("Connect & check")).clicked() {
                        action = Some(probe_row.clone());
                    }
                });
            }
            ui.separator();
            ui.collapsing("Add an address manually", |ui| {
                ui.horizontal(|ui| {
                    ui.label("Host"); ui.add(egui::TextEdit::singleline(&mut self.host).char_limit(253).desired_width(140.0));
                    ui.label("User"); ui.add(egui::TextEdit::singleline(&mut self.user).char_limit(64).desired_width(100.0));
                    ui.label("SSH port"); ui.add(egui::TextEdit::singleline(&mut self.port).char_limit(5).desired_width(56.0));
                });
                if ui.add_enabled(idle, egui::Button::new("Connect & check this address")).clicked() {
                    let host = self.host.trim();
                    action = self.port.trim().parse::<u16>().ok()
                        .and_then(|port| Endpoint::new(host, host, self.user.trim(), port));
                    if action.is_none() {
                        self.selected = None;
                        self.report = None;
                        self.status = "Enter a literal hostname or IPv4, a username, and a valid port.".into();
                    }
                }
            });
            if let Some(endpoint) = action { self.start(endpoint, chat); }
            ui.add_space(6.0);
            if self.pending.is_some() { ui.spinner(); }
            ui.label(&self.status);
            if let (Some(row), Some(report)) = (&self.selected, &self.report) {
                ui.separator();
                ui.heading(&row.label);
                ui.label(format!("SSH verified · {}:{} · {}", row.login(), row.port, report.os));
                ui.label(format!("CPU threads: {}", report.cpu.map_or("unknown".to_string(), |v| v.to_string())));
                ui.label(format!("Available RAM: {}", report.ram_kib.map_or("unknown".to_string(), |v| format!("{:.1} GiB",v as f64/1048576.0))));
                ui.label(format!("DRM devices visible: {}", report.drm_devices.map_or("unknown".to_string(), |v| v.to_string())));
                if let Some((total, free)) = report.vram {
                    let gib = 1073741824.0;
                    ui.label(format!("Largest reported GPU: {:.1} GiB free / {:.1} GiB VRAM", free as f64/gib, total as f64/gib));
                } else {
                    ui.label("GPU VRAM: not reported by this OS/driver.");
                }
                ui.small("This is an inventory snapshot, not a GPU worker or model compatibility test.");
                if report.os == "Linux" && report.cpu.is_some() && report.rpc_present {
                    ui.label("CPU worker candidate · ggml-rpc-server is installed. No listener was checked or started.");
                    if ui.button("Add CPU worker & open Chat").clicked() {
                        match chat.add_checked_cpu_worker(&row.worker_line()) {
                            Ok(()) => show_chat = true,
                            Err(msg) => self.status = msg,
                        }
                    }
                    ui.small("In Chat, review the worker settings. Turn on Start RPC workers over SSH only if you want FASTLINK to start the worker.");
                } else {
                    ui.label("SSH access verified; ggml-rpc-server was not found. Nothing is installed automatically.");
                    if report.os == "Linux" && report.arch == "x86_64" {
                        if !self.install_consent && ui.button("Review CPU worker installation").clicked() {
                            self.install_consent = true;
                        }
                        if self.install_consent {
                            ui.group(|ui| {
                                ui.label(format!("Install on {}:{}?", row.login(), row.port));
                                ui.label("Downloads the pinned, SHA-256-verified llama.cpp b12521 CPU bundle (~24 MB) from ggml-org into the remote home directory. No sudo, model, or worker startup.");
                                ui.horizontal(|ui|{
                                    if ui.button("Install CPU runtime").clicked() { install_target = Some(row.clone()); }
                                    if ui.button("Cancel").clicked() { self.install_consent = false; }
                                });
                            });
                        }
                    } else {
                        ui.small("Automatic install is limited to direct SSH Linux x86_64 hosts; for other platforms follow the worker setup guide.");
                    }
                }
            }
            ui.small("Direct OpenSSH connections only: aliases needing Include, Match, a jump host, or custom routing are not automatically expanded. Chat's optional key and known-hosts paths are used.");
        });
        if let Some(target) = install_target {
            self.install(target, chat);
        }
        show_chat
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn config_lists_exact_hosts_without_reading_proxy_rules() {
        let rows = parse_config("Host *\n User wrong\nHost pc pc2\n HostName 192.0.2.5 # note\n User = alice\n Port 2222\nHost bad? good\nHost forwarded\n ProxyJump other\nMatch host pc\n User later\nHost ok\n", "fallback");
        assert_eq!(
            rows.iter()
                .map(|row| row.label.as_str())
                .collect::<Vec<_>>(),
            ["pc", "pc2", "ok"]
        );
        assert_eq!(rows[0].worker_line(), "alice@192.0.2.5 2222 50052 CPU");
        assert_eq!(rows[2].user, "fallback");
    }
    #[test]
    fn endpoint_rejects_flags_or_shell_code() {
        for host in ["-oProxyCommand=x", "x;y", "a\nb", "host%h", "::1", "x@foo"] {
            assert!(Endpoint::new("label", host, "u", 22).is_none());
        }
    }
    #[test]
    fn probe_is_opt_in_and_strict_with_no_tunnel_or_server_command() {
        let ep = Endpoint::new("label", "host", "user", 222).unwrap();
        let args = ssh_args(
            &ep,
            &SshOptions {
                start_rpc: true,
                ..Default::default()
            },
            RemoteAction::Read,
        );
        assert!(args.windows(2).any(|p| p == ["-F", "/dev/null"]));
        assert!(args.iter().any(|a| a == "StrictHostKeyChecking=yes"));
        assert!(args.iter().any(|a| a == "ClearAllForwardings=yes"));
        assert!(!args.iter().any(|a| a == "-L" || a == "-tt"));
        assert!(args.last().unwrap().contains("command -v ggml-rpc-server"));
        assert!(!args.last().unwrap().contains("--host"));
        assert!(SshSetup::default().pending.is_none());
    }
    #[test]
    fn install_uses_fixed_remote_script_without_allocating_terminal() {
        let endpoint = Endpoint::new("known", "host", "user", 222).unwrap();
        let args = ssh_args(&endpoint, &SshOptions::default(), RemoteAction::Install);
        assert!(args.contains(&"-T".to_string()));
        assert!(!args.iter().any(|a| a == "-L" || a == "-tt" || a == "-n"));
        assert_eq!(
            args.last().unwrap(),
            crate::worker_install::WORKER_INSTALL_COMMAND
        );
        assert!(!SshSetup::default().install_consent);
    }
    #[test]
    fn reports_unknowns_without_inventing_gpu_support() {
        let report =
            parse_report("FASTLINK_SSH_V1\nos=Linux\narch=x86_64\ncpu=8\nram_kib=\ndrm_devices=2\nvram_total=16\nvram_free=8\nrpc=yes\n")
                .unwrap();
        assert_eq!(report.cpu, Some(8));
        assert_eq!(report.ram_kib, None);
        assert!(report.rpc_present);
        assert_eq!(report.vram, Some((16, 8)));
        assert!(parse_report(
            "FASTLINK_SSH_V1\nos=Linux\narch=x86_64\ncpu=8\nram_kib=3\ndrm_devices=2\nvram_total=16\nvram_free=8\nrpc=yes\nextra"
        )
        .is_err());
    }
    #[test]
    #[ignore = "opt-in physical smoke requires a known SSH endpoint"]
    fn physical_probe() {
        let address = std::env::var("FASTLINK_TEST_SSH_HOST").unwrap();
        let user = std::env::var("FASTLINK_TEST_SSH_USER").unwrap();
        let port = std::env::var("FASTLINK_TEST_SSH_PORT")
            .unwrap_or_else(|_| "22".into())
            .parse()
            .unwrap();
        let endpoint = Endpoint::new("physical", &address, &user, port).unwrap();
        let result = probe(&endpoint, &SshOptions::default()).unwrap();
        assert_eq!(result.os, "Linux");
        assert!(result.cpu.is_some());
        assert!(result.ram_kib.is_some());
        println!(
            "SSH passed. CPU and RAM confirmed; DRM = {:?}; VRAM metrics = {}; RPC in PATH = {}",
            result.drm_devices,
            result.vram.is_some(),
            result.rpc_present
        );
    }
}
