// n4-syscheck: low-latency fleet system check + real-time graphical telemetry + all-device SSH toolkit.
// Zero external crates. Build with `cargo build --release`, or:
//   rustc --edition 2021 -O -o n4-syscheck src/main.rs
// Fleet, checks and title come from a plain-text config file (see `n4-syscheck init`).

use std::collections::VecDeque;
use std::env;
use std::f64::consts::PI;
use std::fs;
use std::io::{self, Read, Write};
use std::net::{SocketAddr, TcpStream, ToSocketAddrs};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc, Mutex, OnceLock};
use std::thread;
use std::time::{Duration, Instant};

#[derive(Clone, Copy, PartialEq, Eq)]
enum DeviceGroup {
    Local,
    Compute,
    Linux,
    Android,
    Standby,
}

#[derive(Clone, Copy)]
struct Device {
    name: &'static str,
    ip: &'static str,
    port: u16,
    group: DeviceGroup,
    role: &'static str,
}

// --- Config (plain text, no serde) ---

const EXAMPLE_CONFIG: &str = "# n4-syscheck fleet config
# Location: $N4_SYSCHECK_CONFIG or ~/.config/n4-syscheck/fleet.conf
# Lines are whitespace-separated. Everything after '#' is a comment.

# Header shown above the dashboard
title   MY FLEET

# device <name> <ip-or-host> <ssh-port> <group> <role text...>
#   group: local | compute | linux | android | standby
#   Exactly one 'local' device (the machine you run this on).
#   <name> is passed to ssh, so your ~/.ssh/config User/IdentityFile still apply;
#   HostName and Port are forced from this file.
#   Android devices: run sshd in Termux (default port 8022).
#   Standby devices only get an SSH check with --all.
device  laptop    127.0.0.1    22    local    workstation (local)
device  server    10.0.0.10    22    compute  always-on server
device  minipc    10.0.0.11    22    linux    gateway / router
device  phone     10.0.0.20    8022  android  termux phone
device  spare     10.0.0.30    22    standby  sleeps most of the time

# http <label> <host> <port> <path>        -> passes on 200/204/301/302/401/404
http    Ollama    127.0.0.1    11434  /api/version

# cmd <label> <binary> [args...]           -> passes on exit 0 + non-empty stdout
cmd     Tailscale tailscale status --peers=false

# adb                                       -> passes if `adb devices` lists >= 1 device
adb
";

fn leak(s: &str) -> &'static str {
    Box::leak(s.to_string().into_boxed_str())
}

struct Config {
    title: &'static str,
    fleet: Vec<Device>,
    extra_checks: Vec<(&'static str, CheckKind)>,
    source: String,
}

static CONFIG: OnceLock<Config> = OnceLock::new();

fn config_path() -> PathBuf {
    if let Ok(p) = env::var("N4_SYSCHECK_CONFIG") {
        return PathBuf::from(p);
    }
    let base = env::var("XDG_CONFIG_HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|_| PathBuf::from(env::var("HOME").unwrap_or_else(|_| ".".into())).join(".config"));
    base.join("n4-syscheck").join("fleet.conf")
}

fn parse_config(text: &str, source: String) -> Result<Config, String> {
    let src = source.clone();
    let mut cfg = Config { title: "FLEET", fleet: Vec::new(), extra_checks: Vec::new(), source };
    for (ln, raw) in text.lines().enumerate() {
        let line = raw.split('#').next().unwrap_or("").trim();
        if line.is_empty() {
            continue;
        }
        let p: Vec<&str> = line.split_whitespace().collect();
        let err = |m: &str| format!("{}:{}: {}", src, ln + 1, m);
        match p[0] {
            "title" if p.len() >= 2 => cfg.title = leak(&p[1..].join(" ")),
            "device" if p.len() >= 5 => {
                let port: u16 = p[3].parse().map_err(|_| err("bad port"))?;
                let group = match p[4] {
                    "local" => DeviceGroup::Local,
                    "compute" => DeviceGroup::Compute,
                    "linux" => DeviceGroup::Linux,
                    "android" => DeviceGroup::Android,
                    "standby" => DeviceGroup::Standby,
                    _ => return Err(err("group must be local|compute|linux|android|standby")),
                };
                let role = if p.len() > 5 { p[5..].join(" ") } else { String::new() };
                cfg.fleet.push(Device { name: leak(p[1]), ip: leak(p[2]), port, group, role: leak(&role) });
            }
            "http" if p.len() >= 5 => {
                let port: u16 = p[3].parse().map_err(|_| err("bad port"))?;
                cfg.extra_checks.push((leak(p[1]), CheckKind::Http { host: leak(p[2]), port, path: leak(p[4]) }));
            }
            "cmd" if p.len() >= 3 => {
                let args: Vec<&'static str> = p[3..].iter().map(|a| leak(a)).collect();
                cfg.extra_checks.push((
                    leak(p[1]),
                    CheckKind::Cmd { bin: leak(p[2]), args: Box::leak(args.into_boxed_slice()), expect_nonempty: true },
                ));
            }
            "adb" => cfg.extra_checks.push(("ADB devices", CheckKind::AdbCount)),
            _ => return Err(err("unrecognised line")),
        }
    }
    let locals = cfg.fleet.iter().filter(|d| d.group == DeviceGroup::Local).count();
    if locals == 0 {
        cfg.fleet.insert(0, Device { name: "local", ip: "127.0.0.1", port: 22, group: DeviceGroup::Local, role: "this machine" });
    } else if locals > 1 {
        return Err("only one device may use group 'local'".into());
    }
    Ok(cfg)
}

fn load_config() -> &'static Config {
    CONFIG.get_or_init(|| {
        let path = config_path();
        match fs::read_to_string(&path) {
            Ok(t) => match parse_config(&t, path.display().to_string()) {
                Ok(c) => c,
                Err(e) => {
                    eprintln!("n4-syscheck: config error: {}", e);
                    std::process::exit(2);
                }
            },
            Err(_) => parse_config("", "(no config: local machine only — run `n4-syscheck init`)".into())
                .expect("empty config is valid"),
        }
    })
}

fn fleet() -> &'static [Device] {
    &load_config().fleet
}

fn local_name() -> &'static str {
    fleet().iter().find(|d| d.group == DeviceGroup::Local).map(|d| d.name).unwrap_or("local")
}

fn cmd_init(args: &[String]) -> i32 {
    let path = config_path();
    let force = args.iter().any(|a| a == "--force");
    if args.iter().any(|a| a == "--print") {
        print!("{}", EXAMPLE_CONFIG);
        return 0;
    }
    if path.exists() && !force {
        eprintln!("{} already exists (use --force to overwrite, --print to view the template)", path.display());
        return 1;
    }
    if let Some(dir) = path.parent() {
        if let Err(e) = fs::create_dir_all(dir) {
            eprintln!("cannot create {}: {}", dir.display(), e);
            return 1;
        }
    }
    match fs::write(&path, EXAMPLE_CONFIG) {
        Ok(_) => {
            println!("wrote {} — edit it to describe your fleet", path.display());
            0
        }
        Err(e) => {
            eprintln!("cannot write {}: {}", path.display(), e);
            1
        }
    }
}

#[derive(Clone)]
enum CheckKind {
    Http { host: &'static str, port: u16, path: &'static str },
    Ssh { alias: &'static str, ip: &'static str, port: u16 },
    Cmd { bin: &'static str, args: &'static [&'static str], expect_nonempty: bool },
    AdbCount,
}

#[derive(Clone)]
struct CheckSpec {
    id: usize,
    label: &'static str,
    kind: CheckKind,
}

#[derive(Clone)]
struct CheckResult {
    id: usize,
    label: &'static str,
    ok: bool,
    ms: f64,
    detail: String,
}

fn build_checks(include_all: bool) -> Vec<CheckSpec> {
    let cfg = load_config();
    let mut checks = Vec::new();
    for (label, kind) in &cfg.extra_checks {
        checks.push(CheckSpec { id: checks.len(), label, kind: kind.clone() });
    }
    for d in cfg.fleet.iter().filter(|d| d.group != DeviceGroup::Local) {
        if d.group == DeviceGroup::Standby && !include_all {
            continue;
        }
        checks.push(CheckSpec {
            id: checks.len(),
            label: leak(&format!("SSH {}", d.name)),
            kind: CheckKind::Ssh { alias: d.name, ip: d.ip, port: d.port },
        });
    }
    checks
}

// --- Real-Time Telemetry Sampler (non-blocking background thread) ---

#[derive(Clone, Default)]
struct RemoteTelemetry {
    online: bool,
    probed: bool,
    miss_count: u8,
    prev_cpu: Option<(u64, u64)>,
    prev_net: Option<(u64, u64)>,
    prev_ts: Option<Instant>,
    cpu_pct: Option<f64>,
    cpu_hist: VecDeque<f64>,
    cores: u32,
    freq_ghz: Option<f64>,
    thr_run: Option<u32>,
    thr_tot: Option<u32>,
    ram_used_gb: f64,
    ram_total_gb: f64,
    ram_pct: f64,
    swp_used_gb: f64,
    swp_total_gb: f64,
    load1: Option<f64>,
    temp_c: Option<f64>,
    disk_pct: Option<u32>,
    bat_pct: Option<u32>,
    gpu_pct: Option<f64>,
    vram_used_mb: Option<f64>,
    vram_total_mb: Option<f64>,
    gpu_temp: Option<f64>,
    gpu_watts: Option<f64>,
    net_rx_kbps: Option<f64>,
    net_tx_kbps: Option<f64>,
    uptime_s: Option<u64>,
    ssh_ms: f64,
}

#[derive(Clone, Default)]
struct MemPoolState {
    local_swap_used_gb: f64,
    local_swap_total_gb: f64,
    remote_pool_used_gb: f64,
    remote_pool_total_gb: f64,
    remote_devs: usize,
}

#[derive(Clone, Default)]
struct TelemetryState {
    cpu_pct: f64,
    cpu_hist: VecDeque<f64>,
    cores: u32,
    freq_ghz: Option<f64>,
    thr_run: Option<u32>,
    thr_tot: Option<u32>,
    ram_used_gb: f64,
    ram_total_gb: f64,
    ram_pct: f64,
    swp_used_gb: f64,
    swp_total_gb: f64,
    disk_pct: Option<u32>,
    temp_c: Option<f64>,
    gpu_pct: f64,
    gpu_temp: f64,
    gpu_watts: Option<f64>,
    vram_used_mb: f64,
    vram_total_mb: f64,
    gpu_ok: bool,
    gpu_hist: VecDeque<f64>,
    net_rx_kbps: f64,
    net_tx_kbps: f64,
    net_hist: VecDeque<f64>,
    mesh_avg_ms: f64,
    mesh_alive: usize,
    mesh_hist: VecDeque<f64>,
    mesh_nodes: Vec<(String, f64)>,
    mem_pool: MemPoolState,
    remotes: Vec<(String, DeviceGroup, RemoteTelemetry)>,
}

const HIST_LEN: usize = 24;
const REMOTE_HIST_LEN: usize = 10;

// POSIX sh -c wrapper keeps the probe working when the remote login shell is fish, bash, ash or Termux
const REMOTE_TELEM_CMD: &str = "sh -c 'awk \"NR==1{print \\\"C\\\",\\$5+\\$6,\\$2+\\$3+\\$4+\\$5+\\$6+\\$7+\\$8}\" /proc/stat 2>/dev/null; awk \"/MemTotal/{t=\\$2}/MemAvailable/{a=\\$2}/SwapTotal/{st=\\$2}/SwapFree/{sf=\\$2}END{if(t>0)print \\\"M\\\",t,a,st+0,sf+0}\" /proc/meminfo 2>/dev/null; awk \"{print \\\"L\\\",\\$1,\\$4}\" /proc/loadavg 2>/dev/null; awk \"NR==1{print \\\"T\\\",\\$1}\" /sys/class/thermal/thermal_zone0/temp 2>/dev/null; printf \"N %s\\n\" \"$(nproc 2>/dev/null || grep -c ^processor /proc/cpuinfo 2>/dev/null || echo 0)\"; awk \"{s+=\\$1;n++}END{if(n)printf \\\"F %.0f\\n\\\",s/n}\" /sys/devices/system/cpu/cpu*/cpufreq/scaling_cur_freq 2>/dev/null; { if [ -d /data/app ]; then df -k /data; else df -k /; fi; } 2>/dev/null | awk \"NR==2{print \\\"D\\\",\\$5}\"; awk -F: \"NR>2 && \\$1!~/lo|docker|veth/{split(\\$2,a,\\\" \\\");rx+=a[1];tx+=a[9]}END{if(rx+tx>0)print \\\"W\\\",rx,tx}\" /proc/net/dev 2>/dev/null; b=$(cat /sys/class/power_supply/BAT*/capacity /sys/class/power_supply/battery/capacity 2>/dev/null | head -n1); [ -n \"$b\" ] && printf \"B %s\\n\" \"$b\"; u=$(cut -d. -f1 /proc/uptime 2>/dev/null); [ -n \"$u\" ] && printf \"U %s\\n\" \"$u\"; g=$(nvidia-smi --query-gpu=utilization.gpu,memory.used,memory.total,temperature.gpu,power.draw --format=csv,noheader,nounits 2>/dev/null | head -n1); case \"$g\" in [0-9]*) printf \"G %s\\n\" \"$g\" ;; esac; true'";

fn parse_remote_telem(out: &str, prev: &RemoteTelemetry, ssh_ms: f64) -> RemoteTelemetry {
    let now = Instant::now();
    let dt = prev.prev_ts.map(|t| now.duration_since(t).as_secs_f64().max(0.1)).unwrap_or(1.0);
    let mut next = prev.clone();
    next.online = true;
    next.probed = true;
    next.miss_count = 0;
    next.ssh_ms = ssh_ms;
    next.prev_ts = Some(now);

    for line in out.lines() {
        let p: Vec<&str> = line.split_whitespace().collect();
        if p.is_empty() {
            continue;
        }
        match p[0] {
            "C" if p.len() >= 3 => {
                if let (Ok(idle), Ok(tot)) = (p[1].parse::<u64>(), p[2].parse::<u64>()) {
                    if let Some((pi, pt)) = prev.prev_cpu {
                        if tot > pt {
                            let di = idle.saturating_sub(pi) as f64;
                            let dtot = (tot - pt) as f64;
                            let pct = ((1.0 - di / dtot) * 100.0).clamp(0.0, 100.0);
                            next.cpu_pct = Some(pct);
                            if next.cpu_hist.len() >= REMOTE_HIST_LEN {
                                next.cpu_hist.pop_front();
                            }
                            next.cpu_hist.push_back(pct);
                        }
                    }
                    next.prev_cpu = Some((idle, tot));
                }
            }
            "M" if p.len() >= 3 => {
                if let (Ok(tot_kb), Ok(av_kb)) = (p[1].parse::<f64>(), p[2].parse::<f64>()) {
                    if tot_kb > 0.0 {
                        let used_kb = (tot_kb - av_kb).max(0.0);
                        next.ram_total_gb = tot_kb / 1048576.0;
                        next.ram_used_gb = used_kb / 1048576.0;
                        next.ram_pct = (used_kb / tot_kb) * 100.0;
                    }
                }
                if p.len() >= 5 {
                    if let (Ok(st), Ok(sf)) = (p[3].parse::<f64>(), p[4].parse::<f64>()) {
                        next.swp_total_gb = st / 1048576.0;
                        next.swp_used_gb = (st - sf).max(0.0) / 1048576.0;
                    }
                }
            }
            "L" if p.len() >= 2 => {
                if let Ok(ld) = p[1].parse::<f64>() {
                    next.load1 = Some(ld);
                }
                if p.len() >= 3 {
                    if let Some((r, t)) = p[2].split_once('/') {
                        next.thr_run = r.parse().ok();
                        next.thr_tot = t.parse().ok();
                    }
                }
            }
            "T" if p.len() >= 2 => {
                if let Ok(raw) = p[1].parse::<f64>() {
                    next.temp_c = Some(if raw > 1000.0 { raw / 1000.0 } else { raw });
                }
            }
            "N" if p.len() >= 2 => {
                if let Ok(c) = p[1].parse::<u32>() {
                    if c > 0 {
                        next.cores = c;
                    }
                }
            }
            "F" if p.len() >= 2 => {
                if let Ok(khz) = p[1].parse::<f64>() {
                    if khz > 0.0 {
                        next.freq_ghz = Some(khz / 1_000_000.0);
                    }
                }
            }
            "D" if p.len() >= 2 => {
                next.disk_pct = p[1].trim_end_matches('%').parse().ok();
            }
            "B" if p.len() >= 2 => {
                next.bat_pct = p[1].parse().ok();
            }
            "U" if p.len() >= 2 => {
                next.uptime_s = p[1].parse().ok();
            }
            "W" if p.len() >= 3 => {
                if let (Ok(rx), Ok(tx)) = (p[1].parse::<u64>(), p[2].parse::<u64>()) {
                    if let Some((prx, ptx)) = prev.prev_net {
                        next.net_rx_kbps = Some(rx.saturating_sub(prx) as f64 / 1024.0 / dt);
                        next.net_tx_kbps = Some(tx.saturating_sub(ptx) as f64 / 1024.0 / dt);
                    }
                    next.prev_net = Some((rx, tx));
                }
            }
            "G" => {
                let rest = line.trim_start_matches("G ").trim();
                let cols: Vec<&str> = rest.split(',').map(|s| s.trim()).collect();
                if cols.len() >= 4 {
                    next.gpu_pct = cols[0].parse().ok();
                    next.vram_used_mb = cols[1].parse().ok();
                    next.vram_total_mb = cols[2].parse().ok();
                    next.gpu_temp = cols[3].parse().ok();
                    if cols.len() >= 5 {
                        next.gpu_watts = cols[4].parse().ok();
                    }
                }
            }
            _ => {}
        }
    }
    next
}

fn read_local_extra() -> (u32, Option<f64>, Option<u32>, Option<u32>, f64, f64, Option<u32>, Option<f64>) {
    let cores = thread::available_parallelism().map(|n| n.get() as u32).unwrap_or(0);
    // Average scaling_cur_freq across CPUs
    let mut sum_khz = 0.0f64;
    let mut cnt = 0usize;
    for i in 0..cores.max(1) {
        let p = format!("/sys/devices/system/cpu/cpu{}/cpufreq/scaling_cur_freq", i);
        if let Ok(s) = fs::read_to_string(&p) {
            if let Ok(v) = s.trim().parse::<f64>() {
                sum_khz += v;
                cnt += 1;
            }
        }
    }
    let freq_ghz = if cnt > 0 { Some(sum_khz / cnt as f64 / 1_000_000.0) } else { None };
    let (thr_run, thr_tot) = fs::read_to_string("/proc/loadavg")
        .ok()
        .and_then(|s| s.split_whitespace().nth(3).map(|x| x.to_string()))
        .and_then(|pair| pair.split_once('/').map(|(a, b)| (a.parse().ok(), b.parse().ok())))
        .unwrap_or((None, None));
    let mut swp_t = 0.0f64;
    let mut swp_f = 0.0f64;
    if let Ok(m) = fs::read_to_string("/proc/meminfo") {
        for l in m.lines() {
            if l.starts_with("SwapTotal:") {
                swp_t = l.split_whitespace().nth(1).and_then(|s| s.parse().ok()).unwrap_or(0.0);
            } else if l.starts_with("SwapFree:") {
                swp_f = l.split_whitespace().nth(1).and_then(|s| s.parse().ok()).unwrap_or(0.0);
            }
        }
    }
    let disk_pct = Command::new("df")
        .args(["-k", "/"])
        .stdin(Stdio::null())
        .output()
        .ok()
        .and_then(|o| {
            String::from_utf8_lossy(&o.stdout)
                .lines()
                .nth(1)
                .and_then(|l| l.split_whitespace().nth(4))
                .and_then(|p| p.trim_end_matches('%').parse().ok())
        });
    let temp_c = fs::read_to_string("/sys/class/thermal/thermal_zone0/temp")
        .ok()
        .and_then(|s| s.trim().parse::<f64>().ok())
        .map(|v| if v > 1000.0 { v / 1000.0 } else { v });
    (cores, freq_ghz, thr_run, thr_tot, (swp_t - swp_f).max(0.0) / 1048576.0, swp_t / 1048576.0, disk_pct, temp_c)
}

fn read_mem_pool() -> MemPoolState {
    let mut mp = MemPoolState::default();
    if let Ok(sw) = fs::read_to_string("/proc/swaps") {
        for line in sw.lines().skip(1) {
            let cols: Vec<&str> = line.split_whitespace().collect();
            if cols.len() >= 4 {
                let name = cols[0];
                let size_gb = cols[2].parse::<f64>().unwrap_or(0.0) / 1048576.0;
                let used_gb = cols[3].parse::<f64>().unwrap_or(0.0) / 1048576.0;
                if name.starts_with("/dev/nbd") || name.starts_with("/dev/dm-") {
                    mp.remote_pool_total_gb += size_gb;
                    mp.remote_pool_used_gb += used_gb;
                    mp.remote_devs += 1;
                } else {
                    mp.local_swap_total_gb += size_gb;
                    mp.local_swap_used_gb += used_gb;
                }
            }
        }
    }
    mp
}

fn push_hist(q: &mut VecDeque<f64>, val: f64) {
    if q.len() >= HIST_LEN {
        q.pop_front();
    }
    q.push_back(val);
}

fn read_cpu_times() -> Option<(u64, u64)> {
    let text = fs::read_to_string("/proc/stat").ok()?;
    let line = text.lines().next()?;
    let vals: Vec<u64> = line
        .split_whitespace()
        .skip(1)
        .filter_map(|s| s.parse::<u64>().ok())
        .collect();
    if vals.len() < 4 {
        return None;
    }
    let idle = vals[3] + vals.get(4).copied().unwrap_or(0);
    let total: u64 = vals.iter().sum();
    Some((idle, total))
}

fn read_meminfo() -> (f64, f64, f64) {
    let text = match fs::read_to_string("/proc/meminfo") {
        Ok(t) => t,
        Err(_) => return (0.0, 0.0, 0.0),
    };
    let mut total_kb = 0f64;
    let mut avail_kb = 0f64;
    for line in text.lines() {
        if line.starts_with("MemTotal:") {
            total_kb = line.split_whitespace().nth(1).and_then(|s| s.parse().ok()).unwrap_or(0.0);
        } else if line.starts_with("MemAvailable:") {
            avail_kb = line.split_whitespace().nth(1).and_then(|s| s.parse().ok()).unwrap_or(0.0);
        }
    }
    if total_kb <= 0.0 {
        return (0.0, 0.0, 0.0);
    }
    let used_kb = (total_kb - avail_kb).max(0.0);
    let total_gb = total_kb / 1048576.0;
    let used_gb = used_kb / 1048576.0;
    let pct = (used_kb / total_kb) * 100.0;
    (used_gb, total_gb, pct)
}

fn read_net_bytes() -> (u64, u64) {
    let text = match fs::read_to_string("/proc/net/dev") {
        Ok(t) => t,
        Err(_) => return (0, 0),
    };
    let mut rx = 0u64;
    let mut tx = 0u64;
    for line in text.lines().skip(2) {
        if let Some((iface, rest)) = line.split_once(':') {
            let iface = iface.trim();
            if iface == "lo" || iface.starts_with("docker") || iface.starts_with("veth") {
                continue;
            }
            let cols: Vec<u64> = rest.split_whitespace().filter_map(|s| s.parse().ok()).collect();
            if cols.len() >= 9 {
                rx = rx.saturating_add(cols[0]);
                tx = tx.saturating_add(cols[8]);
            }
        }
    }
    (rx, tx)
}

fn read_gpu_metrics() -> Option<(f64, f64, f64, f64, Option<f64>)> {
    let out = Command::new("nvidia-smi")
        .args(["--query-gpu=utilization.gpu,memory.used,memory.total,temperature.gpu,power.draw", "--format=csv,noheader,nounits"])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    let s = String::from_utf8_lossy(&out.stdout);
    let cols: Vec<&str> = s.lines().next()?.split(',').map(|p| p.trim()).collect();
    if cols.len() >= 4 {
        let u = cols[0].parse::<f64>().ok()?;
        let vu = cols[1].parse::<f64>().ok()?;
        let vt = cols[2].parse::<f64>().ok()?;
        let temp = cols[3].parse::<f64>().ok()?;
        let watts = cols.get(4).and_then(|w| w.parse::<f64>().ok());
        Some((u, vu, vt, temp, watts))
    } else {
        None
    }
}

fn start_telemetry_sampler(stop: Arc<AtomicBool>) -> Arc<Mutex<TelemetryState>> {
    let mut init = TelemetryState::default();
    for d in fleet().iter().filter(|d| d.group != DeviceGroup::Local) {
        init.remotes.push((d.name.to_string(), d.group, RemoteTelemetry::default()));
    }
    let state = Arc::new(Mutex::new(init));
    let st_fast = Arc::clone(&state);
    let stop_fast = Arc::clone(&stop);

    // Fast sampler (250ms): /proc/stat, /proc/meminfo, /proc/net/dev
    thread::spawn(move || {
        let mut prev_cpu = read_cpu_times();
        let mut prev_net = read_net_bytes();
        let mut prev_t = Instant::now();
        while !stop_fast.load(Ordering::Relaxed) {
            thread::sleep(Duration::from_millis(250));
            let now = Instant::now();
            let dt = now.duration_since(prev_t).as_secs_f64().max(0.05);
            prev_t = now;

            let cur_cpu = read_cpu_times();
            let cpu_pct = match (prev_cpu, cur_cpu) {
                (Some((pi, pt)), Some((ci, ct))) if ct > pt => {
                    let di = ci.saturating_sub(pi) as f64;
                    let dtot = (ct - pt) as f64;
                    ((1.0 - di / dtot) * 100.0).clamp(0.0, 100.0)
                }
                _ => 0.0,
            };
            prev_cpu = cur_cpu;

            let (ram_used, ram_total, ram_pct) = read_meminfo();
            let cur_net = read_net_bytes();
            let rx_kbps = cur_net.0.saturating_sub(prev_net.0) as f64 / 1024.0 / dt;
            let tx_kbps = cur_net.1.saturating_sub(prev_net.1) as f64 / 1024.0 / dt;
            prev_net = cur_net;

            if let Ok(mut s) = st_fast.lock() {
                s.cpu_pct = cpu_pct;
                push_hist(&mut s.cpu_hist, cpu_pct);
                s.ram_used_gb = ram_used;
                s.ram_total_gb = ram_total;
                s.ram_pct = ram_pct;
                s.net_rx_kbps = rx_kbps;
                s.net_tx_kbps = tx_kbps;
                push_hist(&mut s.net_hist, rx_kbps + tx_kbps);
            }
        }
    });

    // Medium sampler (1.0s): GPU + local extra + mem pool
    let st_med = Arc::clone(&state);
    let stop_med = Arc::clone(&stop);
    thread::spawn(move || {
        let mut tick = 0u64;
        while !stop_med.load(Ordering::Relaxed) {
            let gpu = read_gpu_metrics();
            let (cores, freq_ghz, thr_run, thr_tot, swp_u, swp_t, disk_pct, temp_c) = read_local_extra();
            let mp = if tick % 3 == 0 { Some(read_mem_pool()) } else { None };
            tick += 1;
            if let Ok(mut s) = st_med.lock() {
                s.cores = cores;
                s.freq_ghz = freq_ghz;
                s.thr_run = thr_run;
                s.thr_tot = thr_tot;
                s.swp_used_gb = swp_u;
                s.swp_total_gb = swp_t;
                s.disk_pct = disk_pct;
                s.temp_c = temp_c;
                if let Some(m) = mp {
                    s.mem_pool = m;
                }
                if let Some((u, v_used, v_tot, temp, watts)) = gpu {
                    s.gpu_ok = true;
                    s.gpu_pct = u;
                    s.vram_used_mb = v_used;
                    s.vram_total_mb = v_tot;
                    s.gpu_temp = temp;
                    s.gpu_watts = watts;
                    push_hist(&mut s.gpu_hist, u);
                }
            }
            for _ in 0..10 {
                if stop_med.load(Ordering::Relaxed) {
                    break;
                }
                thread::sleep(Duration::from_millis(100));
            }
        }
    });

    // Fleet remote SSH telemetry sampler (every 2.0s in parallel across all remote devices)
    let st_rem = Arc::clone(&state);
    let stop_rem = Arc::clone(&stop);
    thread::spawn(move || {
        let remote_devs: Vec<Device> = fleet()
            .iter()
            .filter(|d| d.group != DeviceGroup::Local)
            .copied()
            .collect();
        while !stop_rem.load(Ordering::Relaxed) {
            let prev_map: Vec<(String, RemoteTelemetry)> = st_rem
                .lock()
                .map(|s| s.remotes.iter().map(|(n, _, r)| (n.clone(), r.clone())).collect())
                .unwrap_or_default();

            let (tx, rx) = mpsc::channel();
            for d in remote_devs.iter().copied() {
                let tx = tx.clone();
                let prev = prev_map
                    .iter()
                    .find(|(n, _)| n == d.name)
                    .map(|(_, r)| r.clone())
                    .unwrap_or_default();
                thread::spawn(move || {
                    let t0 = Instant::now();
                    if !has_control_socket(d.ip, d.port) && !tcp_reachable(d.ip, d.port, 500) {
                        let mut off = prev;
                        off.online = false;
                        off.probed = true;
                        let _ = tx.send((d.name, off));
                        return;
                    }
                    let (ok, _rc, out, _err) = run_ssh_cmd(d.name, d.ip, d.port, REMOTE_TELEM_CMD, 3);
                    let ms = t0.elapsed().as_secs_f64() * 1000.0;
                    if ok && !out.is_empty() {
                        let parsed = parse_remote_telem(&out, &prev, ms);
                        let _ = tx.send((d.name, parsed));
                    } else {
                        let mut off = prev;
                        off.probed = true;
                        off.miss_count = off.miss_count.saturating_add(1);
                        if off.miss_count >= 2 || !off.online {
                            off.online = false;
                        }
                        let _ = tx.send((d.name, off));
                    }
                });
            }
            drop(tx);

            let updates: Vec<(&'static str, RemoteTelemetry)> = rx.into_iter().collect();
            if let Ok(mut s) = st_rem.lock() {
                for (name, rt) in updates {
                    if let Some(entry) = s.remotes.iter_mut().find(|(n, _, _)| n == name) {
                        entry.2 = rt;
                    }
                }
                // Mesh RTT = SSH round-trip of the telemetry probe across online remotes
                let mut nodes: Vec<(String, f64)> = s
                    .remotes
                    .iter()
                    .filter(|(_, _, r)| r.online && r.ssh_ms > 0.0)
                    .map(|(n, _, r)| (n.clone(), r.ssh_ms))
                    .collect();
                nodes.sort_by(|a, b| a.1.partial_cmp(&b.1).unwrap_or(std::cmp::Ordering::Equal));
                s.mesh_alive = nodes.len();
                if !nodes.is_empty() {
                    let avg = nodes.iter().map(|(_, r)| *r).sum::<f64>() / nodes.len() as f64;
                    s.mesh_avg_ms = avg;
                    push_hist(&mut s.mesh_hist, avg);
                }
                s.mesh_nodes = nodes;
            }

            for _ in 0..10 {
                if stop_rem.load(Ordering::Relaxed) {
                    break;
                }
                thread::sleep(Duration::from_millis(100));
            }
        }
    });

    state
}

fn sparkline(hist: &VecDeque<f64>, max_hint: f64, width: usize, r: u8, g: u8, b: u8) -> String {
    const BARS: [char; 8] = ['▁', '▂', '▃', '▄', '▅', '▆', '▇', '█'];
    let peak = hist
        .iter()
        .copied()
        .fold(max_hint, f64::max)
        .max(0.001);
    let pad = width.saturating_sub(hist.len());
    let mut out = String::with_capacity(width * 18);
    if pad > 0 {
        out.push_str("\x1b[38;2;45;60;75m");
        for _ in 0..pad {
            out.push('·');
        }
    }
    for (i, &v) in hist.iter().rev().take(width).collect::<Vec<_>>().into_iter().rev().enumerate() {
        let ratio = (v / peak).clamp(0.0, 1.0);
        let idx = ((ratio * 7.0).round() as usize).min(7);
        let fade = 0.55 + 0.45 * (i as f64 / width.max(1) as f64);
        let cr = ((r as f64) * fade).min(255.0) as u8;
        let cg = ((g as f64) * fade).min(255.0) as u8;
        let cb = ((b as f64) * fade).min(255.0) as u8;
        out.push_str(&format!("\x1b[38;2;{};{};{}m{}", cr, cg, cb, BARS[idx]));
    }
    out.push_str("\x1b[0m");
    out
}

fn fmt_rate(kbps: f64) -> String {
    if kbps >= 1024.0 {
        format!("{:5.1} MB/s", kbps / 1024.0)
    } else {
        format!("{:5.1} KB/s", kbps)
    }
}

fn progress_bar(pct: f64, width: usize) -> String {
    let filled = ((pct / 100.0) * width as f64).round().clamp(0.0, width as f64) as usize;
    let empty = width.saturating_sub(filled);
    let color = if pct > 85.0 {
        "\x1b[38;2;255;110;90m"
    } else if pct > 65.0 {
        "\x1b[38;2;255;200;85m"
    } else {
        "\x1b[38;2;80;235;190m"
    };
    format!("{}{}\x1b[38;2;55;70;85m{}\x1b[0m", color, "█".repeat(filled), "░".repeat(empty))
}

// --- Network & SSH Helpers ---

fn has_control_socket(ip: &str, port: u16) -> bool {
    let home = env::var("HOME").unwrap_or_else(|_| "/tmp".into());
    let suffix = format!("@{}:{}", ip, port);
    if let Ok(rd) = fs::read_dir(format!("{}/.ssh", home)) {
        for entry in rd.flatten() {
            if let Some(name) = entry.file_name().to_str() {
                if name.starts_with("cm-") && name.ends_with(&suffix) {
                    return true;
                }
            }
        }
    }
    false
}

fn tcp_reachable(ip: &str, port: u16, timeout_ms: u64) -> bool {
    let addr_str = format!("{}:{}", ip, port);
    let addr: SocketAddr = match addr_str.to_socket_addrs().ok().and_then(|mut it| it.next()) {
        Some(a) => a,
        None => return false,
    };
    TcpStream::connect_timeout(&addr, Duration::from_millis(timeout_ms)).is_ok()
}

fn probe_http(host: &str, port: u16, path: &str) -> (bool, String) {
    let addr_str = format!("{}:{}", host, port);
    let addr: SocketAddr = match addr_str.to_socket_addrs().ok().and_then(|mut it| it.next()) {
        Some(a) => a,
        None => return (false, "resolve err".into()),
    };
    let mut stream = match TcpStream::connect_timeout(&addr, Duration::from_millis(1200)) {
        Ok(s) => s,
        Err(e) => return (false, format!("conn: {}", e.kind())),
    };
    let _ = stream.set_read_timeout(Some(Duration::from_millis(1200)));
    let _ = stream.set_write_timeout(Some(Duration::from_millis(1200)));
    let req = format!("GET {} HTTP/1.1\r\nHost: {}\r\nConnection: close\r\n\r\n", path, host);
    if stream.write_all(req.as_bytes()).is_err() {
        return (false, "write err".into());
    }
    let mut buf = [0u8; 64];
    match stream.read(&mut buf) {
        Ok(n) if n > 0 => {
            let line = String::from_utf8_lossy(&buf[..n]);
            let code = line.split_whitespace().nth(1).unwrap_or("000").to_string();
            let ok = matches!(code.as_str(), "200" | "204" | "301" | "302" | "401" | "404");
            (ok, format!("HTTP {}", code))
        }
        _ => (false, "no resp".into()),
    }
}

fn control_path_opt() -> String {
    let home = env::var("HOME").unwrap_or_else(|_| "/tmp".into());
    format!("ControlPath={}/.ssh/cm-%r@%h:%p", home)
}

fn run_ssh_cmd(alias: &str, ip: &str, port: u16, cmd: &str, timeout_sec: u64) -> (bool, i32, String, String) {
    let ct = format!("ConnectTimeout={}", timeout_sec);
    let cp = control_path_opt();
    let hn = format!("HostName={}", ip);
    let pt = port.to_string();
    let out = Command::new("ssh")
        .args([
            "-o", "BatchMode=yes",
            "-o", &ct,
            "-o", "ControlMaster=auto",
            "-o", &cp,
            "-o", "ControlPersist=10m",
            "-o", &hn,
            "-p", &pt,
            alias,
            cmd,
        ])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .output();

    match out {
        Ok(o) => {
            let code = o.status.code().unwrap_or(-1);
            let stdout = String::from_utf8_lossy(&o.stdout).trim().to_string();
            let stderr = String::from_utf8_lossy(&o.stderr).trim().to_string();
            (o.status.success(), code, stdout, stderr)
        }
        Err(e) => (false, -1, String::new(), e.to_string()),
    }
}

fn run_check(spec: &CheckSpec) -> CheckResult {
    let t0 = Instant::now();
    let (ok, detail) = match &spec.kind {
        CheckKind::Http { host, port, path } => probe_http(host, *port, path),
        CheckKind::Ssh { alias, ip, port } => {
            if !has_control_socket(ip, *port) && !tcp_reachable(ip, *port, 700) {
                (false, "unreachable".into())
            } else {
                let (ok, _code, stdout, stderr) = run_ssh_cmd(alias, ip, *port, "uname -n", 2);
                if ok {
                    let name = stdout.lines().next().unwrap_or("ok").to_string();
                    (true, name)
                } else {
                    let err = stderr.lines().next().unwrap_or("ssh fail").chars().take(28).collect();
                    (false, err)
                }
            }
        }
        CheckKind::Cmd { bin, args, expect_nonempty } => {
            match Command::new(bin).args(*args).stdin(Stdio::null()).output() {
                Ok(o) => {
                    let s = String::from_utf8_lossy(&o.stdout);
                    let ok = o.status.success() && (!expect_nonempty || !s.trim().is_empty());
                    let detail = if bin == &"tailscale" && ok {
                        "online".into()
                    } else if ok {
                        "ok".into()
                    } else {
                        "failed".into()
                    };
                    (ok, detail)
                }
                Err(_) => (false, "missing".into()),
            }
        }
        CheckKind::AdbCount => {
            match Command::new("adb").arg("devices").stdin(Stdio::null()).output() {
                Ok(o) => {
                    let s = String::from_utf8_lossy(&o.stdout);
                    let cnt = s.lines().skip(1).filter(|l| l.ends_with("\tdevice")).count();
                    (cnt > 0, format!("{} online", cnt))
                }
                Err(_) => (false, "adb missing".into()),
            }
        }
    };
    let ms = t0.elapsed().as_secs_f64() * 1000.0;
    CheckResult {
        id: spec.id,
        label: spec.label,
        ok,
        ms,
        detail,
    }
}

// --- Pure-Rust WAV Synth (zero external audio assets) ---

fn write_wav(path: &Path, samples: &[i16], sample_rate: u32) -> io::Result<()> {
    let mut f = fs::File::create(path)?;
    let data_len = (samples.len() * 2) as u32;
    let riff_len = 36 + data_len;
    f.write_all(b"RIFF")?;
    f.write_all(&riff_len.to_le_bytes())?;
    f.write_all(b"WAVEfmt ")?;
    f.write_all(&16u32.to_le_bytes())?;
    f.write_all(&1u16.to_le_bytes())?;
    f.write_all(&1u16.to_le_bytes())?;
    f.write_all(&sample_rate.to_le_bytes())?;
    f.write_all(&(sample_rate * 2).to_le_bytes())?;
    f.write_all(&2u16.to_le_bytes())?;
    f.write_all(&16u16.to_le_bytes())?;
    f.write_all(b"data")?;
    f.write_all(&data_len.to_le_bytes())?;
    let mut bytes = Vec::with_capacity(samples.len() * 2);
    for &s in samples {
        bytes.extend_from_slice(&s.to_le_bytes());
    }
    f.write_all(&bytes)?;
    Ok(())
}

fn synth_ping(freq: f64, dur_s: f64) -> Vec<i16> {
    let sr = 44100.0;
    let n = (sr * dur_s) as usize;
    let mut out = Vec::with_capacity(n);
    for i in 0..n {
        let t = i as f64 / sr;
        let attack = (t / 0.005).min(1.0);
        let decay = (-t * 18.0).exp();
        let env = attack * decay;
        let s = (2.0 * PI * freq * t).sin() * 0.72
            + (2.0 * PI * freq * 2.0 * t).sin() * 0.18
            + (2.0 * PI * freq * 3.0 * t).sin() * 0.06;
        out.push((s * env * 14000.0) as i16);
    }
    out
}

fn synth_clear_chord() -> Vec<i16> {
    let sr = 44100.0;
    let dur_s = 1.15;
    let n = (sr * dur_s) as usize;
    let mut out = Vec::with_capacity(n);
    for i in 0..n {
        let t = i as f64 / sr;
        let bass_f = 95.0 - 43.0 * (t / dur_s).min(1.0);
        let bass_env = (t / 0.06).min(1.0) * (-t * 2.4).exp();
        let bass = (2.0 * PI * bass_f * t).sin() * bass_env * 0.48;

        let chime_env = (t / 0.03).min(1.0) * (-t * 3.1).exp();
        let chime = ((2.0 * PI * 523.25 * t).sin() * 0.25
            + (2.0 * PI * 659.25 * t).sin() * 0.22
            + (2.0 * PI * 783.99 * t).sin() * 0.20
            + (2.0 * PI * 1174.66 * t).sin() * 0.12)
            * chime_env;
        let v = (bass + chime).clamp(-0.98, 0.98);
        out.push((v * 18000.0) as i16);
    }
    out
}

fn synth_fail_tone() -> Vec<i16> {
    let sr = 44100.0;
    let n = (sr * 0.18) as usize;
    let mut out = Vec::with_capacity(n);
    for i in 0..n {
        let t = i as f64 / sr;
        let env = (t / 0.008).min(1.0) * (-t * 10.0).exp();
        let s = (2.0 * PI * 210.0 * t).sin() * 0.6 + (2.0 * PI * 155.0 * t).sin() * 0.4;
        out.push((s * env * 13000.0) as i16);
    }
    out
}

struct AudioEngine {
    enabled: bool,
    player: Option<&'static str>,
    dir: PathBuf,
}

impl AudioEngine {
    fn new(mute: bool) -> Self {
        if mute {
            return Self { enabled: false, player: None, dir: PathBuf::new() };
        }
        let player = ["pw-play", "paplay", "aplay"].iter().copied().find(|bin| {
            Command::new("sh")
                .args(["-c", &format!("command -v {} >/dev/null 2>&1", bin)])
                .status()
                .map(|s| s.success())
                .unwrap_or(false)
        });
        let dir = PathBuf::from("/tmp/n4-syscheck-sfx");
        if player.is_some() {
            let _ = fs::create_dir_all(&dir);
        }
        Self { enabled: player.is_some(), player, dir }
    }

    fn play_wav_async(&self, path: PathBuf) {
        if !self.enabled {
            return;
        }
        if let Some(player) = self.player {
            thread::spawn(move || {
                let _ = Command::new(player)
                    .arg(&path)
                    .stdin(Stdio::null())
                    .stdout(Stdio::null())
                    .stderr(Stdio::null())
                    .status();
            });
        }
    }

    fn play_step(&self, step_idx: usize, ok: bool) {
        if !self.enabled {
            return;
        }
        if !ok {
            let p = self.dir.join("fail.wav");
            if !p.exists() {
                let _ = write_wav(&p, &synth_fail_tone(), 44100);
            }
            self.play_wav_async(p);
            return;
        }
        const FREQS: &[f64] = &[
            523.25, 587.33, 659.25, 783.99, 880.00,
            1046.50, 1174.66, 1318.51, 1567.98, 1760.00,
            1975.53, 2093.00, 2349.32, 2637.02, 2793.83,
        ];
        let f = FREQS[step_idx % FREQS.len()];
        let p = self.dir.join(format!("ping_{}.wav", step_idx));
        if !p.exists() {
            let _ = write_wav(&p, &synth_ping(f, 0.14), 44100);
        }
        self.play_wav_async(p);
    }

    fn play_clear(&self) {
        if !self.enabled {
            return;
        }
        let p = self.dir.join("clear.wav");
        if !p.exists() {
            let _ = write_wav(&p, &synth_clear_chord(), 44100);
        }
        self.play_wav_async(p);
    }
}

// --- Braille Truecolor Waveform + Real-Time Telemetry Renderer ---

fn render_wave(width_cols: usize, height_rows: usize, phase: f64, energy: f64, all_ok: bool) -> Vec<String> {
    let pw = width_cols * 2;
    let ph = height_rows * 4;
    let mut grid = vec![vec![0u8; width_cols]; height_rows];
    let mut col_strands = vec![vec![0u8; width_cols]; height_rows];

    let strands: &[(f64, f64, f64, f64)] = &[
        (1.0, 0.0, 1.00, 1.0),
        (1.45, 1.2, 0.72, 2.0),
        (2.10, 2.4, 0.48, 3.0),
        (0.70, 3.8, 0.55, 4.0),
    ];

    for x in 0..pw {
        let nx = x as f64 / (pw as f64);
        let window = (nx * PI).sin().powf(1.35);
        for (si, &(freq, p_off, amp, _)) in strands.iter().enumerate() {
            let y_norm = (nx * freq * 2.0 * PI - phase * (1.0 + si as f64 * 0.25) + p_off).sin()
                * window
                * amp
                * energy;
            let py = (((1.0 - y_norm) * 0.5) * (ph as f64 - 1.0)).round() as isize;
            if py >= 0 && (py as usize) < ph {
                let cx = x / 2;
                let cy = (py as usize) / 4;
                let dx = x % 2;
                let dy = (py as usize) % 4;
                let bit = match (dx, dy) {
                    (0, 0) => 0x01,
                    (0, 1) => 0x02,
                    (0, 2) => 0x04,
                    (1, 0) => 0x08,
                    (1, 1) => 0x10,
                    (1, 2) => 0x20,
                    (0, 3) => 0x40,
                    (1, 3) => 0x80,
                    _ => 0,
                };
                grid[cy][cx] |= bit;
                col_strands[cy][cx] = (si + 1) as u8;
            }
        }
    }

    let mut lines = Vec::with_capacity(height_rows);
    for r in 0..height_rows {
        let mut line = String::with_capacity(width_cols * 20);
        for c in 0..width_cols {
            let bits = grid[r][c];
            if bits == 0 {
                line.push(' ');
            } else {
                let ch = char::from_u32(0x2800 + bits as u32).unwrap_or(' ');
                let t = c as f64 / width_cols.max(1) as f64;
                let (cr, cg, cb) = if all_ok {
                    let strand_boost = if col_strands[r][c] == 1 { 45 } else { 0 };
                    let rr = (40.0 + 165.0 * t).min(255.0) as u8;
                    let gg = (225.0 - 95.0 * (t - 0.35).abs() + strand_boost as f64).min(255.0) as u8;
                    let bb = (255.0 - 15.0 * t).min(255.0) as u8;
                    (rr, gg, bb)
                } else {
                    let rr = 255u8;
                    let gg = (165.0 - 90.0 * t) as u8;
                    let bb = (60.0 + 60.0 * t) as u8;
                    (rr, gg, bb)
                };
                line.push_str(&format!("\x1b[38;2;{};{};{}m{}", cr, cg, cb, ch));
            }
        }
        line.push_str("\x1b[0m");
        lines.push(line);
    }
    lines
}

fn term_width() -> usize {
    if let Ok(c) = env::var("COLUMNS") {
        if let Ok(v) = c.parse::<usize>() {
            if v >= 60 {
                return v.min(140);
            }
        }
    }
    116
}

fn is_tty() -> bool {
    Command::new("test")
        .args(["-t", "1"])
        .status()
        .map(|s| s.success())
        .unwrap_or(false)
}

// Terminal raw-ish non-blocking key reader guard (restores stty + cursor on Drop)
struct TermGuard {
    active: bool,
}

impl TermGuard {
    fn enter(enable_keys: bool) -> Self {
        print!("\x1b[?25l");
        let _ = io::stdout().flush();
        if enable_keys {
            let _ = Command::new("stty")
                .args(["-icanon", "-echo", "min", "0", "time", "0"])
                .stdin(Stdio::inherit())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status();
        }
        Self { active: enable_keys }
    }

    fn poll_quit(&self) -> bool {
        if !self.active {
            return false;
        }
        let mut buf = [0u8; 8];
        if let Ok(n) = io::stdin().read(&mut buf) {
            for &b in &buf[..n] {
                if b == b'q' || b == b'Q' || b == 27 || b == 3 {
                    return true;
                }
            }
        }
        false
    }
}

impl Drop for TermGuard {
    fn drop(&mut self) {
        if self.active {
            let _ = Command::new("stty")
                .arg("sane")
                .stdin(Stdio::inherit())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status();
        }
        print!("\x1b[?25h\x1b[0m");
        let _ = io::stdout().flush();
    }
}

const MAX_REMOTE_ROWS: usize = 16;

fn draw_frame(
    specs: &[CheckSpec],
    results: &[Option<CheckResult>],
    done_count: usize,
    phase: f64,
    energy: f64,
    finished: bool,
    live_mode: bool,
    wall_ms: f64,
    tel: &TelemetryState,
    first_frame: bool,
) {
    let w = term_width();
    let total = specs.len();
    let passed = results.iter().filter(|r| r.as_ref().map(|x| x.ok).unwrap_or(false)).count();
    let failed = results.iter().filter(|r| r.as_ref().map(|x| !x.ok).unwrap_or(false)).count();
    let all_ok = failed == 0;

    // Fixed per run: 3 header + 7 wave + 1 gap + grid rows + 5 telemetry + 1 divider + remote rows + 1 footer
    let grid_rows = ((total + 2) / 3).max(5);
    let remote_rows = tel.remotes.len().min(MAX_REMOTE_ROWS);
    let viewport_lines = 18 + grid_rows + remote_rows;

    let mut out = String::with_capacity(12288);
    if !first_frame {
        out.push_str(&format!("\x1b[{}A\r", viewport_lines));
    }

    // Header (3 lines)
    let title = if !finished {
        "System Check"
    } else if all_ok {
        "System clear"
    } else {
        "System degraded"
    };
    let title_color = if !finished {
        "\x1b[1;38;2;235;245;255m"
    } else if all_ok {
        "\x1b[1;38;2;90;245;210m"
    } else {
        "\x1b[1;38;2;255;140;90m"
    };
    let badge = if !finished {
        format!("{} of {} checks", done_count, total)
    } else if all_ok {
        format!("{} of {} checks · Ready · {:.0}ms", passed, total, wall_ms)
    } else {
        format!("{}/{} passed · {} failed · {:.0}ms", passed, total, failed, wall_ms)
    };
    let sub_s = if live_mode { format!("{} · LIVE TELEMETRY", load_config().title) } else { load_config().title.to_string() };
    let sub = sub_s.as_str();
    let pad_s = w.saturating_sub(sub.len()) / 2;
    let pad_t = w.saturating_sub(title.len()) / 2;
    let pad_b = w.saturating_sub(badge.len() + 6) / 2;
    out.push_str(&format!("\x1b[2K{}\x1b[38;2;105;155;195m{}\x1b[0m\n", " ".repeat(pad_s), sub));
    out.push_str(&format!("\x1b[2K{}{}{}\x1b[0m\n", " ".repeat(pad_t), title_color, title));
    out.push_str(&format!("\x1b[2K{}\x1b[38;2;140;180;210m[ {} ]\x1b[0m\n", " ".repeat(pad_b), badge));

    // Waveform (7 lines)
    let wave = render_wave(w.saturating_sub(2), 7, phase, energy, all_ok);
    for line in wave {
        out.push_str("\x1b[2K ");
        out.push_str(&line);
        out.push('\n');
    }
    out.push_str("\x1b[2K\n"); // line 11

    // 3-column check grid (grid_rows lines)
    let cols = 3usize;
    let rows = ((total + cols - 1) / cols).max(5);
    let col_w = (w.saturating_sub(4)) / cols;
    let spin_chars = ['⠋', '⠙', '⠹', '⠸', '⠼', '⠴', '⠦', '⠧', '⠇', '⠏'];
    let spin = spin_chars[((phase * 4.0) as usize) % spin_chars.len()];

    for r in 0..rows {
        out.push_str("\x1b[2K  ");
        for c in 0..cols {
            let idx = c * rows + r;
            if idx < total {
                let label = specs[idx].label;
                let cell = match &results[idx] {
                    Some(res) if res.ok => {
                        let ms_s = format!("{:.0}ms", res.ms);
                        let gap = col_w.saturating_sub(label.len() + ms_s.len() + 4).max(1);
                        format!(
                            "\x1b[38;2;70;240;170m✓\x1b[0m \x1b[38;2;225;235;245m{}\x1b[0m{}\x1b[38;2;115;140;160m{}\x1b[0m  ",
                            label, " ".repeat(gap), ms_s
                        )
                    }
                    Some(_) => {
                        let tag = "FAIL";
                        let gap = col_w.saturating_sub(label.len() + tag.len() + 4).max(1);
                        format!(
                            "\x1b[38;2;255;95;95m✗\x1b[0m \x1b[38;2;255;170;170m{}\x1b[0m{}\x1b[38;2;255;95;95m{}\x1b[0m  ",
                            label, " ".repeat(gap), tag
                        )
                    }
                    None => {
                        let gap = col_w.saturating_sub(label.len() + 4).max(1);
                        format!(
                            "\x1b[38;2;90;180;255m{}\x1b[0m \x1b[38;2;120;135;150m{}\x1b[0m{}  ",
                            spin, label, " ".repeat(gap)
                        )
                    }
                };
                out.push_str(&cell);
            } else {
                out.push_str(&" ".repeat(col_w));
            }
        }
        out.push('\n');
    }

    // Real-time graphical telemetry block (5 lines)
    let div_label = " LIVE TELEMETRY ";
    let side = w.saturating_sub(div_label.len() + 4) / 2;
    out.push_str(&format!(
        "\x1b[2K  \x1b[38;2;55;85;115m{}\x1b[38;2;110;195;240m{}\x1b[38;2;55;85;115m{}\x1b[0m\n",
        "─".repeat(side), div_label, "─".repeat(side)
    ));

    let cpu_sp = sparkline(&tel.cpu_hist, 100.0, 18, 75, 225, 255);
    let ram_bar = progress_bar(tel.ram_pct, 10);
    let loc_freq = tel.freq_ghz.map(|f| format!("{:.2}GHz", f)).unwrap_or_else(|| "-".into());
    let loc_thr = match (tel.thr_run, tel.thr_tot) {
        (Some(r), Some(t)) => format!("{}/{}", r, t),
        _ => "-".into(),
    };
    out.push_str(&format!(
        "\x1b[2K  \x1b[38;2;130;175;210mCPU\x1b[0m  {} \x1b[1;38;2;225;245;255m{:5.1}%\x1b[0m \x1b[38;2;140;190;220m{}c@{} thr:{}\x1b[0m  \x1b[38;2;130;175;210mRAM\x1b[0m {} \x1b[38;2;210;230;245m{:.1}/{:.1}G({:.0}%)\x1b[0m\n",
        cpu_sp, tel.cpu_pct, tel.cores, loc_freq, loc_thr, ram_bar, tel.ram_used_gb, tel.ram_total_gb, tel.ram_pct
    ));

    let gpu_sp = sparkline(&tel.gpu_hist, 100.0, 18, 165, 130, 255);
    if tel.gpu_ok {
        let gw = tel.gpu_watts.map(|w| format!(" · {:.0}W", w)).unwrap_or_default();
        out.push_str(&format!(
            "\x1b[2K  \x1b[38;2;165;140;245mGPU\x1b[0m  {} \x1b[1;38;2;235;225;255m{:5.1}%\x1b[0m \x1b[38;2;210;220;245m{:.0}/{:.0}M · {:.0}°C{}\x1b[0m  \x1b[38;2;130;175;210mSWP\x1b[0m \x1b[38;2;200;220;235m{:.1}/{:.0}G\x1b[0m  \x1b[38;2;130;175;210mDSK\x1b[0m \x1b[38;2;200;220;235m{}%\x1b[0m\n",
            gpu_sp, tel.gpu_pct, tel.vram_used_mb, tel.vram_total_mb, tel.gpu_temp, gw,
            tel.swp_used_gb, tel.swp_total_gb, tel.disk_pct.unwrap_or(0)
        ));
    } else {
        out.push_str(&format!(
            "\x1b[2K  \x1b[38;2;165;140;245mGPU\x1b[0m  {} \x1b[38;2;120;135;150mprobing...\x1b[0m\n",
            gpu_sp
        ));
    }

    let net_sp = sparkline(&tel.net_hist, 256.0, 18, 70, 240, 175);
    let mesh_sp = sparkline(&tel.mesh_hist, 20.0, 14, 95, 195, 255);
    out.push_str(&format!(
        "\x1b[2K  \x1b[38;2;80;225;175mNET\x1b[0m  {} \x1b[38;2;110;245;190m↓{}\x1b[0m \x1b[38;2;115;195;255m↑{}\x1b[0m   \x1b[38;2;110;185;245mRTT \x1b[0m {} \x1b[38;2;210;235;255m{:4.1}ms\x1b[0m·\x1b[38;2;80;240;175m{}↑\x1b[0m\n",
        net_sp, fmt_rate(tel.net_rx_kbps), fmt_rate(tel.net_tx_kbps), mesh_sp, tel.mesh_avg_ms, tel.mesh_alive
    ));

    // Aggregated fleet core / thread / RAM / swap summary (1 line)
    let mut tot_cores = tel.cores;
    let mut tot_ram_u = tel.ram_used_gb;
    let mut tot_ram_t = tel.ram_total_gb;
    let mut tot_thr = tel.thr_tot.unwrap_or(0);
    let mut up_nodes = 1usize; // local machine
    for (_, _, rt) in &tel.remotes {
        if rt.online {
            up_nodes += 1;
            tot_cores += rt.cores;
            tot_ram_u += rt.ram_used_gb;
            tot_ram_t += rt.ram_total_gb;
            tot_thr += rt.thr_tot.unwrap_or(0);
        }
    }
    out.push_str(&format!(
        "\x1b[2K  \x1b[1;38;2;115;215;255mPOOL\x1b[0m \x1b[38;2;225;240;255m{}c · {} thr · RAM {:.1}/{:.1}G · RSWAP {:.1}/{:.1}G ({} devs) + SWP {:.1}/{:.0}G · {}/{} UP\x1b[0m\n",
        tot_cores, tot_thr, tot_ram_u, tot_ram_t,
        tel.mem_pool.remote_pool_used_gb, tel.mem_pool.remote_pool_total_gb, tel.mem_pool.remote_devs,
        tel.mem_pool.local_swap_used_gb, tel.mem_pool.local_swap_total_gb,
        up_nodes, fleet().len()
    ));
    // Per-node live fleet SSH telemetry (1 divider + one line per remote device)
    let fdiv = " FLEET ALL-DEVICE TELEMETRY (CORES · GHZ · THR · RAM · SWP · GPU/BAT · NET · DSK · TEMP · RTT) ";
    let fdiv_trim: String = fdiv.chars().take(w.saturating_sub(6)).collect();
    let fside = w.saturating_sub(fdiv_trim.len() + 4) / 2;
    out.push_str(&format!(
        "\x1b[2K  \x1b[38;2;55;85;115m{}\x1b[38;2;110;195;240m{}\x1b[38;2;55;85;115m{}\x1b[0m\n",
        "─".repeat(fside), fdiv_trim, "─".repeat(fside)
    ));

    for (name, group, rt) in tel.remotes.iter().take(MAX_REMOTE_ROWS) {
        let mesh_rtt = tel
            .mesh_nodes
            .iter()
            .find(|(n, _)| n == name)
            .map(|(_, r)| *r);
        if !rt.probed {
            out.push_str(&format!(
                "\x1b[2K  \x1b[38;2;90;160;220m◌\x1b[0m \x1b[38;2;140;160;180m{:<8}\x1b[0m \x1b[38;2;95;115;135mprobing full telemetry...\x1b[0m\n",
                name
            ));
        } else if !rt.online {
            let st_label = if *group == DeviceGroup::Standby { "SLEEP (standby)" } else { "OFFLINE" };
            out.push_str(&format!(
                "\x1b[2K  \x1b[38;2;105;115;130m○\x1b[0m \x1b[38;2;125;135;150m{:<8}\x1b[0m \x1b[38;2;110;120;135m{}\x1b[0m\n",
                name, st_label
            ));
        } else {
            let cpu_sp = sparkline(&rt.cpu_hist, 100.0, 6, 75, 225, 255);
            let cpu_s = rt.cpu_pct.map(|v| format!("{:3.0}%", v)).unwrap_or_else(|| "  - ".into());
            let freq_s = rt.freq_ghz.map(|f| format!("{:.2}G", f)).unwrap_or_else(|| "  -  ".into());
            let core_s = if rt.cores > 0 { format!("{:>2}c", rt.cores) } else { " - ".into() };
            let thr_s = match (rt.thr_run, rt.thr_tot) {
                (Some(r), Some(t)) => format!("{}/{:<4}", r, t),
                _ => "   -  ".into(),
            };
            let ram_s = format!("{:4.1}/{:<4.1}G({:2.0}%)", rt.ram_used_gb, rt.ram_total_gb, rt.ram_pct);
            let swp_s = if rt.swp_total_gb > 0.05 {
                format!("{:.1}/{:.0}G", rt.swp_used_gb, rt.swp_total_gb)
            } else {
                "-".into()
            };
            let extra_s = if let (Some(gp), Some(gt)) = (rt.gpu_pct, rt.gpu_temp) {
                if let Some(bp) = rt.bat_pct {
                    format!("G{:2.0}%/{:.0}° B{}%", gp, gt, bp)
                } else {
                    format!("G{:2.0}%/{:.0}°", gp, gt)
                }
            } else if let Some(bp) = rt.bat_pct {
                format!("BAT {:3}%", bp)
            } else {
                "-".into()
            };
            let net_s = match (rt.net_rx_kbps, rt.net_tx_kbps) {
                (Some(rx), Some(tx)) => format!("↓{:<4.0}K↑{:<4.0}K", rx.min(9999.0), tx.min(9999.0)),
                _ => "-".into(),
            };
            let dsk_s = rt.disk_pct.map(|d| format!("{:3}%", d)).unwrap_or_else(|| "  - ".into());
            let temp_s = match rt.temp_c {
                Some(t) if t >= 80.0 => format!("\x1b[38;2;255;105;90m{:2.0}°C\x1b[0m", t),
                Some(t) if t >= 60.0 => format!("\x1b[38;2;255;205;90m{:2.0}°C\x1b[0m", t),
                Some(t) => format!("\x1b[38;2;90;235;190m{:2.0}°C\x1b[0m", t),
                None => "\x1b[38;2;100;115;130m  - \x1b[0m".into(),
            };
            let rtt_s = match mesh_rtt {
                Some(r) => format!("\x1b[38;2;110;210;255m{:4.1}ms\x1b[0m", r),
                None => format!("\x1b[38;2;120;145;165m{:4.0}ms\x1b[0m", rt.ssh_ms),
            };
            out.push_str(&format!(
                "\x1b[2K  \x1b[38;2;75;240;175m●\x1b[0m \x1b[1;38;2;220;235;250m{:<8}\x1b[0m {} \x1b[38;2;225;240;255m{}\x1b[0m \x1b[38;2;130;190;230m{} {}\x1b[0m \x1b[38;2;165;195;215m{}\x1b[0m \x1b[38;2;205;225;240m{}\x1b[0m \x1b[38;2;150;175;195mS:{:<7}\x1b[0m \x1b[38;2;180;160;245m{:<12}\x1b[0m \x1b[38;2;100;215;175m{:<12}\x1b[0m \x1b[38;2;155;175;195mD:{}\x1b[0m {} {}\n",
                name, cpu_sp, cpu_s, core_s, freq_s, thr_s, ram_s, swp_s, extra_s, net_s, dsk_s, temp_s, rtt_s
            ));
        }
    }

    // Footer status line
    if finished {
        let msg = if all_ok {
            if live_mode {
                format!("All clear · {}/{} passed · live stream active (press q to exit)", passed, total)
            } else {
                format!("All clear. {} of {} checks passed.", passed, total)
            }
        } else {
            let fails: Vec<&str> = results
                .iter()
                .filter_map(|r| r.as_ref().filter(|x| !x.ok).map(|x| x.label))
                .collect();
            format!("Degraded: {} failed ({}) · press q to exit", failed, fails.join(", "))
        };
        let pad = w.saturating_sub(msg.len()) / 2;
        out.push_str(&format!("\x1b[2K{}\x1b[38;2;160;205;230m{}\x1b[0m\n", " ".repeat(pad), msg));
    } else {
        out.push_str("\x1b[2K\n");
    }

    let mut stdout = io::stdout().lock();
    let _ = stdout.write_all(out.as_bytes());
    let _ = stdout.flush();
}

fn parse_duration_arg(args: &[String]) -> Option<f64> {
    for i in 0..args.len() {
        if args[i] == "--duration" {
            if let Some(v) = args.get(i + 1) {
                if let Ok(sec) = v.parse::<f64>() {
                    return Some(sec);
                }
            }
        }
    }
    None
}

fn cmd_check(args: &[String], force_monitor: bool) -> i32 {
    let fast = args.iter().any(|a| a == "--fast");
    let plain = args.iter().any(|a| a == "--plain") || !is_tty();
    let json = args.iter().any(|a| a == "--json");
    let once = args.iter().any(|a| a == "--once");
    let mute = args.iter().any(|a| a == "--mute") || plain || json || fast || force_monitor;
    let include_all = args.iter().any(|a| a == "--all");
    let max_live_sec = parse_duration_arg(args);

    let specs = build_checks(include_all);
    let total = specs.len();
    let audio = AudioEngine::new(mute);

    let (tx, rx) = mpsc::channel::<CheckResult>();
    let t_start = Instant::now();

    for spec in specs.clone() {
        let tx = tx.clone();
        thread::spawn(move || {
            let res = run_check(&spec);
            let _ = tx.send(res);
        });
    }
    drop(tx);

    let mut results: Vec<Option<CheckResult>> = vec![None; total];
    let mut done_count = 0usize;

    if json || plain || fast {
        while let Ok(res) = rx.recv() {
            let idx = res.id;
            results[idx] = Some(res);
        }
        let wall_ms = t_start.elapsed().as_secs_f64() * 1000.0;
        let passed = results.iter().filter(|r| r.as_ref().map(|x| x.ok).unwrap_or(false)).count();
        if json {
            print!("{{\"status\":\"{}\",\"passed\":{},\"total\":{},\"wall_ms\":{:.1},\"checks\":[",
                if passed == total { "clear" } else { "degraded" }, passed, total, wall_ms);
            for (i, r) in results.iter().enumerate() {
                if let Some(res) = r {
                    if i > 0 { print!(","); }
                    let det = res.detail.replace('"', "\\\"");
                    print!("{{\"label\":\"{}\",\"ok\":{},\"ms\":{:.1},\"detail\":\"{}\"}}",
                        res.label, res.ok, res.ms, det);
                }
            }
            println!("]}}");
        } else {
            println!("System Check — {}/{} passed ({:.1}ms)", passed, total, wall_ms);
            for r in results.iter().flatten() {
                println!("  [{}] {:18} {:6.1}ms  {}", if r.ok { "OK" } else { "FAIL" }, r.label, r.ms, r.detail);
            }
        }
        return if passed == total { 0 } else { 1 };
    }

    // Start real-time background telemetry sampler
    let stop_tel = Arc::new(AtomicBool::new(false));
    let tel_shared = start_telemetry_sampler(Arc::clone(&stop_tel));
    let guard = TermGuard::enter(!once);

    let mut phase = 0.0f64;
    let mut energy = 0.25f64;
    let mut first = true;

    while done_count < total {
        while let Ok(res) = rx.try_recv() {
            let ok = res.ok;
            let idx = res.id;
            results[idx] = Some(res);
            done_count += 1;
            energy = (energy + 0.14).min(0.95);
            audio.play_step(done_count - 1, ok);
        }
        let wall_ms = t_start.elapsed().as_secs_f64() * 1000.0;
        let snap = tel_shared.lock().map(|s| s.clone()).unwrap_or_default();
        draw_frame(&specs, &results, done_count, phase, energy, false, !once, wall_ms, &snap, first);
        first = false;
        phase += 0.24;
        energy = (energy * 0.96).max(0.28);
        if guard.poll_quit() {
            stop_tel.store(true, Ordering::Relaxed);
            return 0;
        }
        thread::sleep(Duration::from_millis(33));
    }

    let wall_ms = t_start.elapsed().as_secs_f64() * 1000.0;
    let passed = results.iter().filter(|r| r.as_ref().map(|x| x.ok).unwrap_or(false)).count();
    if passed == total {
        audio.play_clear();
    }

    // Completion harmonic wave expansion & settle (~0.9s)
    for step in 0..28 {
        let t = step as f64 / 27.0;
        let swell = if t < 0.35 {
            0.35 + (t / 0.35) * 0.65
        } else {
            1.0 - ((t - 0.35) / 0.65) * 0.68
        };
        let snap = tel_shared.lock().map(|s| s.clone()).unwrap_or_default();
        draw_frame(&specs, &results, done_count, phase, swell, true, !once, wall_ms, &snap, first);
        first = false;
        phase += 0.30;
        if guard.poll_quit() {
            stop_tel.store(true, Ordering::Relaxed);
            return if passed == total { 0 } else { 1 };
        }
        thread::sleep(Duration::from_millis(33));
    }

    // Continuous real-time graphical monitoring loop (until 'q' / Ctrl-C or --duration)
    if !once {
        let live_start = Instant::now();
        loop {
            if let Some(limit) = max_live_sec {
                if live_start.elapsed().as_secs_f64() >= limit {
                    break;
                }
            }
            if guard.poll_quit() {
                break;
            }
            let snap = tel_shared.lock().map(|s| s.clone()).unwrap_or_default();
            // Couple waveform energy to live CPU + GPU + Net activity
            let live_energy = (0.26
                + (snap.cpu_pct / 100.0) * 0.42
                + (snap.gpu_pct / 100.0) * 0.22
                + ((snap.net_rx_kbps + snap.net_tx_kbps) / 4096.0).min(0.25))
                .clamp(0.26, 0.96);
            draw_frame(&specs, &results, done_count, phase, live_energy, true, true, wall_ms, &snap, first);
            first = false;
            phase += 0.16 + (snap.cpu_pct / 400.0);
            thread::sleep(Duration::from_millis(40));
        }
    }

    stop_tel.store(true, Ordering::Relaxed);
    drop(guard);
    if passed == total { 0 } else { 1 }
}

// --- All-Device SSH Tools ---

fn select_devices(target: &str) -> Vec<Device> {
    match target {
        "all" => fleet().iter().filter(|d| d.group != DeviceGroup::Local).copied().collect(),
        "active" => fleet().iter().filter(|d| d.group != DeviceGroup::Local && d.group != DeviceGroup::Standby).copied().collect(),
        "linux" => fleet().iter().filter(|d| matches!(d.group, DeviceGroup::Compute | DeviceGroup::Linux | DeviceGroup::Standby)).copied().collect(),
        "compute" => fleet().iter().filter(|d| d.group == DeviceGroup::Compute).copied().collect(),
        "android" => fleet().iter().filter(|d| d.group == DeviceGroup::Android).copied().collect(),
        other => {
            let mut out = Vec::new();
            for part in other.split(',') {
                if let Some(d) = fleet().iter().find(|d| d.name == part.trim()) {
                    out.push(*d);
                }
            }
            out
        }
    }
}

fn cmd_warm() -> i32 {
    let devs = select_devices("all");
    let t_all = Instant::now();
    let (tx, rx) = mpsc::channel();
    for d in devs.clone() {
        let tx = tx.clone();
        thread::spawn(move || {
            let t0 = Instant::now();
            if !tcp_reachable(d.ip, d.port, 700) {
                let _ = tx.send((d.name, false, t0.elapsed().as_secs_f64() * 1000.0, "unreachable".into()));
                return;
            }
            let (ok, _c, out, err) = run_ssh_cmd(d.name, d.ip, d.port, "true", 3);
            let ms = t0.elapsed().as_secs_f64() * 1000.0;
            let info = if ok { "ControlMaster warm".into() } else { err.lines().next().unwrap_or(&out).to_string() };
            let _ = tx.send((d.name, ok, ms, info));
        });
    }
    drop(tx);
    let mut rows: Vec<_> = rx.into_iter().collect();
    rows.sort_by_key(|r| fleet().iter().position(|d| d.name == r.0).unwrap_or(99));
    println!("SSH ControlMaster Warmup ({:.1}ms wall):", t_all.elapsed().as_secs_f64() * 1000.0);
    for (name, ok, ms, info) in rows {
        println!("  [{:4}] {:10} {:6.1}ms  {}", if ok { "WARM" } else { "OFF" }, name, ms, info);
    }
    0
}

fn cmd_devices() -> i32 {
    let devs: Vec<Device> = fleet().to_vec();
    let t_all = Instant::now();
    let (tx, rx) = mpsc::channel();
    let probe_cmd = "printf '%s|%s|%s' \"$(uname -m)\" \"$(cut -d' ' -f1 /proc/loadavg 2>/dev/null || echo -)\" \"$(awk '/MemAvailable/{printf \"%dM\",$2/1024}' /proc/meminfo 2>/dev/null || echo -)\"";

    for d in devs {
        let tx = tx.clone();
        thread::spawn(move || {
            let t0 = Instant::now();
            if d.group == DeviceGroup::Local {
                let out = Command::new("sh").args(["-c", probe_cmd]).output();
                let ms = t0.elapsed().as_secs_f64() * 1000.0;
                let s = out.map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string()).unwrap_or_default();
                let _ = tx.send((d, true, ms, s));
                return;
            }
            if !has_control_socket(d.ip, d.port) && !tcp_reachable(d.ip, d.port, 700) {
                let ms = t0.elapsed().as_secs_f64() * 1000.0;
                let _ = tx.send((d, false, ms, "offline".into()));
                return;
            }
            let (ok, _c, out, err) = run_ssh_cmd(d.name, d.ip, d.port, probe_cmd, 2);
            let ms = t0.elapsed().as_secs_f64() * 1000.0;
            let info = if ok { out } else { err.lines().next().unwrap_or("ssh err").to_string() };
            let _ = tx.send((d, ok, ms, info));
        });
    }
    drop(tx);
    let mut rows: Vec<_> = rx.into_iter().collect();
    rows.sort_by_key(|r| fleet().iter().position(|d| d.name == r.0.name).unwrap_or(99));

    println!("{:<10} {:<16} {:<6} {:>7}  {:<10} {:<6} {:<7} {}",
        "DEVICE", "IP", "STATE", "LAT", "ARCH", "LOAD", "MEMAV", "ROLE");
    for (d, ok, ms, info) in rows {
        let st = if ok { "UP" } else if d.group == DeviceGroup::Standby { "SLEEP" } else { "DOWN" };
        let parts: Vec<&str> = info.split('|').collect();
        let (arch, load, mem) = if ok && parts.len() == 3 {
            (parts[0], parts[1], parts[2])
        } else {
            ("-", "-", "-")
        };
        println!("{:<10} {:<16} {:<6} {:>5.1}ms  {:<10} {:<6} {:<7} {}",
            d.name, d.ip, st, ms, arch, load, mem, d.role);
    }
    println!("Total wall: {:.1}ms", t_all.elapsed().as_secs_f64() * 1000.0);
    0
}

fn cmd_ssh(args: &[String]) -> i32 {
    if args.len() < 2 {
        eprintln!("usage: n4-syscheck ssh <device|all|active|linux|compute|android|a,b> <command...>");
        return 2;
    }
    let target = &args[0];
    let remote_cmd = args[1..].join(" ");
    let devs = select_devices(target);
    if devs.is_empty() {
        eprintln!("unknown device/group: {}", target);
        return 2;
    }

    let t_all = Instant::now();
    let (tx, rx) = mpsc::channel();
    for d in devs {
        let tx = tx.clone();
        let cmd = remote_cmd.clone();
        thread::spawn(move || {
            let t0 = Instant::now();
            if d.group == DeviceGroup::Local {
                let o = Command::new("sh").args(["-c", &cmd]).output();
                let ms = t0.elapsed().as_secs_f64() * 1000.0;
                match o {
                    Ok(o) => {
                        let _ = tx.send((d.name, o.status.success(), o.status.code().unwrap_or(-1), ms,
                            String::from_utf8_lossy(&o.stdout).trim_end().to_string(),
                            String::from_utf8_lossy(&o.stderr).trim_end().to_string()));
                    }
                    Err(e) => {
                        let _ = tx.send((d.name, false, -1, ms, String::new(), e.to_string()));
                    }
                }
                return;
            }
            if !has_control_socket(d.ip, d.port) && !tcp_reachable(d.ip, d.port, 700) {
                let _ = tx.send((d.name, false, 255, t0.elapsed().as_secs_f64() * 1000.0, String::new(), "unreachable".into()));
                return;
            }
            let (ok, code, out, err) = run_ssh_cmd(d.name, d.ip, d.port, &cmd, 3);
            let ms = t0.elapsed().as_secs_f64() * 1000.0;
            let _ = tx.send((d.name, ok, code, ms, out, err));
        });
    }
    drop(tx);

    let mut rows: Vec<_> = rx.into_iter().collect();
    rows.sort_by_key(|r| fleet().iter().position(|d| d.name == r.0).unwrap_or(99));
    let mut any_fail = false;
    for (name, ok, code, ms, out, err) in rows {
        if !ok { any_fail = true; }
        let tag = if ok { "\x1b[32mOK\x1b[0m" } else { "\x1b[31mERR\x1b[0m" };
        println!("=== {} [{} rc={} {:.1}ms] ===", name, tag, code, ms);
        if !out.is_empty() { println!("{}", out); }
        if !err.is_empty() { eprintln!("{}", err); }
    }
    println!("--- wall: {:.1}ms ---", t_all.elapsed().as_secs_f64() * 1000.0);
    if any_fail { 1 } else { 0 }
}

fn cmd_telemetry(args: &[String]) -> i32 {
    let as_json = args.iter().any(|a| a == "--json");
    let t_all = Instant::now();
    let (cores, freq_ghz, thr_run, thr_tot, swp_u, swp_t, disk_pct, temp_c) = read_local_extra();
    let (ram_u, ram_t, ram_p) = read_meminfo();
    let gpu = read_gpu_metrics();
    let mp = read_mem_pool();

    let remote_devs: Vec<Device> = fleet().iter().filter(|d| d.group != DeviceGroup::Local).copied().collect();
    let (tx, rx) = mpsc::channel();
    for d in remote_devs {
        let tx = tx.clone();
        thread::spawn(move || {
            let t0 = Instant::now();
            if !has_control_socket(d.ip, d.port) && !tcp_reachable(d.ip, d.port, 600) {
                let mut rt = RemoteTelemetry::default();
                rt.probed = true;
                let _ = tx.send((d, rt));
                return;
            }
            let (ok, _rc, out, _err) = run_ssh_cmd(d.name, d.ip, d.port, REMOTE_TELEM_CMD, 3);
            let ms = t0.elapsed().as_secs_f64() * 1000.0;
            let rt = if ok && !out.is_empty() {
                parse_remote_telem(&out, &RemoteTelemetry::default(), ms)
            } else {
                let mut r = RemoteTelemetry::default();
                r.probed = true;
                r
            };
            let _ = tx.send((d, rt));
        });
    }
    drop(tx);
    let mut rows: Vec<(Device, RemoteTelemetry)> = rx.into_iter().collect();
    rows.sort_by_key(|r| fleet().iter().position(|d| d.name == r.0.name).unwrap_or(99));
    let wall_ms = t_all.elapsed().as_secs_f64() * 1000.0;

    if as_json {
        print!("{{\"wall_ms\":{:.1},\"mem_pool\":{{\"local_swap_used_gb\":{:.2},\"local_swap_total_gb\":{:.2},\"remote_used_gb\":{:.2},\"remote_total_gb\":{:.2},\"remote_devs\":{}}},\"devices\":[",
            wall_ms, mp.local_swap_used_gb, mp.local_swap_total_gb, mp.remote_pool_used_gb, mp.remote_pool_total_gb, mp.remote_devs);
        print!("{{\"name\":\"{}\",\"online\":true,\"cores\":{},\"freq_ghz\":{:.2},\"thr_run\":{},\"thr_tot\":{},\"ram_used_gb\":{:.2},\"ram_total_gb\":{:.2},\"swp_used_gb\":{:.2},\"swp_total_gb\":{:.2},\"disk_pct\":{},\"temp_c\":{:.1},\"gpu_pct\":{:.1},\"vram_used_mb\":{:.0},\"vram_total_mb\":{:.0},\"gpu_temp\":{:.1},\"gpu_watts\":{:.1}}}",
            local_name(), cores, freq_ghz.unwrap_or(0.0), thr_run.unwrap_or(0), thr_tot.unwrap_or(0), ram_u, ram_t, swp_u, swp_t, disk_pct.unwrap_or(0), temp_c.unwrap_or(0.0),
            gpu.map(|g| g.0).unwrap_or(0.0), gpu.map(|g| g.1).unwrap_or(0.0), gpu.map(|g| g.2).unwrap_or(0.0), gpu.map(|g| g.3).unwrap_or(0.0), gpu.and_then(|g| g.4).unwrap_or(0.0));
        for (d, rt) in &rows {
            let rtt = rt.ssh_ms;
            print!(",{{\"name\":\"{}\",\"online\":{},\"cores\":{},\"freq_ghz\":{:.2},\"thr_run\":{},\"thr_tot\":{},\"ram_used_gb\":{:.2},\"ram_total_gb\":{:.2},\"swp_used_gb\":{:.2},\"swp_total_gb\":{:.2},\"load1\":{:.2},\"disk_pct\":{},\"bat_pct\":{},\"temp_c\":{:.1},\"gpu_pct\":{:.1},\"gpu_temp\":{:.1},\"rtt_ms\":{:.1}}}",
                d.name, rt.online, rt.cores, rt.freq_ghz.unwrap_or(0.0), rt.thr_run.unwrap_or(0), rt.thr_tot.unwrap_or(0),
                rt.ram_used_gb, rt.ram_total_gb, rt.swp_used_gb, rt.swp_total_gb, rt.load1.unwrap_or(0.0),
                rt.disk_pct.unwrap_or(0), rt.bat_pct.unwrap_or(0), rt.temp_c.unwrap_or(0.0),
                rt.gpu_pct.unwrap_or(0.0), rt.gpu_temp.unwrap_or(0.0), rtt);
        }
        println!("]}}");
        return 0;
    }

    println!("ALL-DEVICE TELEMETRY ({:.1}ms wall) | REMOTE SWAP: {:.1}/{:.1}G ({} devs) + LOCAL SWP: {:.1}/{:.0}G",
        wall_ms, mp.remote_pool_used_gb, mp.remote_pool_total_gb, mp.remote_devs, mp.local_swap_used_gb, mp.local_swap_total_gb);
    println!("{:<9} {:<5} {:>4} {:>6} {:<8} {:<15} {:<10} {:<14} {:>4} {:>5} {:>6}",
        "DEVICE", "STATE", "COR", "FREQ", "THREADS", "RAM", "SWAP", "GPU / BAT", "DSK", "TEMP", "RTT");
    let loc_gpu = gpu.map(|g| format!("G:{:.0}% {:.0}/{:.0}G {:.0}°", g.0, g.1/1024.0, g.2/1024.0, g.3)).unwrap_or_else(|| "-".into());
    println!("{:<9} {:<5} {:>3}c {:>5.2}G {:<8} {:>4.1}/{:<4.1}G({:2.0}%) {:>4.1}/{:<4.0}G {:<14} {:>3}% {:>4.0}° {:>5.1}m",
        local_name(), "UP", cores, freq_ghz.unwrap_or(0.0),
        format!("{}/{}", thr_run.unwrap_or(0), thr_tot.unwrap_or(0)),
        ram_u, ram_t, ram_p, swp_u, swp_t, loc_gpu, disk_pct.unwrap_or(0), temp_c.unwrap_or(0.0), 0.0);
    for (d, rt) in &rows {
        if !rt.online {
            println!("{:<9} {:<5}", d.name, if d.group == DeviceGroup::Standby { "SLEEP" } else { "DOWN" });
            continue;
        }
        let rtt = rt.ssh_ms;
        let thr = match (rt.thr_run, rt.thr_tot) { (Some(r), Some(t)) => format!("{}/{}", r, t), _ => "-".into() };
        let extra = if let (Some(gp), Some(gt)) = (rt.gpu_pct, rt.gpu_temp) {
            format!("G:{:.0}% {:.0}°{}", gp, gt, rt.bat_pct.map(|b| format!(" B{}%", b)).unwrap_or_default())
        } else if let Some(b) = rt.bat_pct {
            format!("BAT {}%", b)
        } else {
            "-".into()
        };
        let t_str = rt.temp_c.map(|t| format!("{:>4.0}°", t)).unwrap_or_else(|| "    -".into());
        println!("{:<9} {:<5} {:>3}c {:>5.2}G {:<8} {:>4.1}/{:<4.1}G({:2.0}%) {:>4.1}/{:<4.0}G {:<14} {:>3}% {} {:>5.1}m",
            d.name, "UP", rt.cores, rt.freq_ghz.unwrap_or(0.0), thr,
            rt.ram_used_gb, rt.ram_total_gb, rt.ram_pct, rt.swp_used_gb, rt.swp_total_gb,
            extra, rt.disk_pct.unwrap_or(0), t_str, rtt);
    }
    0
}

fn print_help() {
    println!(
"n4-syscheck — low-latency fleet system check + live graphical telemetry + all-device SSH toolkit

USAGE:
  n4-syscheck [check] [--once|--duration SEC|--fast|--plain|--json|--mute|--all]
      Run all configured checks in parallel with an animated waveform TUI and synth SFX,
      then keep streaming live telemetry (CPU, RAM, GPU, NET, SSH RTT, per-device rows).
      Press 'q' or Ctrl-C to exit the live stream (or pass --once).
  n4-syscheck monitor|live [--duration SEC]
      Jump straight into continuous live monitoring (muted).
  n4-syscheck telemetry [--json]
      One-shot telemetry across all devices (cores, GHz, threads, RAM, swap,
      GPU/VRAM/W, battery, disk, temp, RTT).
  n4-syscheck devices
      Parallel status, SSH latency, arch, load and available RAM for every device.
  n4-syscheck warm
      Pre-warm SSH ControlMaster sockets across the fleet.
  n4-syscheck ssh <target> <cmd...>
      Parallel SSH command execution.
      Targets: all | active | linux | compute | android | name1,name2,...
      (Also available via symlink: n4-ssh <target> <cmd...>)
  n4-syscheck init [--force|--print]
      Write an example config to {}

Config in use: {}",
        config_path().display(),
        load_config().source
    );
}

fn main() {
    let raw_args: Vec<String> = env::args().collect();
    let invoked = Path::new(&raw_args[0])
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("n4-syscheck");

    let args = &raw_args[1..];
    let code = if invoked == "n4-ssh" {
        cmd_ssh(args)
    } else if args.is_empty() || args[0].starts_with('-') {
        cmd_check(args, false)
    } else {
        match args[0].as_str() {
            "check" => cmd_check(&args[1..], false),
            "monitor" | "live" => cmd_check(&args[1..], true),
            "telemetry" | "telem" | "stats" => cmd_telemetry(&args[1..]),
            "devices" | "devs" | "ls" => cmd_devices(),
            "warm" => cmd_warm(),
            "init" => cmd_init(&args[1..]),
            "ssh" | "exec" => cmd_ssh(&args[1..]),
            "-h" | "--help" | "help" => { print_help(); 0 }
            _ => { print_help(); 2 }
        }
    };
    std::process::exit(code);
}
