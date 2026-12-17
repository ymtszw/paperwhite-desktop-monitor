#![windows_subsystem = "windows"]

use axum::{
    Router,
    extract::{ConnectInfo, Request},
    http::{HeaderValue, StatusCode, header},
    middleware::{self, Next},
    response::{Html, IntoResponse, Json, Response},
    routing::get,
};
use base64::Engine;
use hmac::{Hmac, Mac};
use serde::{Deserialize, Serialize};
use sha2::Sha256;
use std::{
    collections::VecDeque,
    fs::OpenOptions,
    io::Write,
    net::{IpAddr, SocketAddr},
    sync::{Arc, Mutex},
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};
use sysinfo::{Components, Disks, System};
use tokio::sync::RwLock;

type HmacSha256 = Hmac<Sha256>;

#[cfg(windows)]
mod win_thermal {
    use std::ffi::OsStr;
    use std::os::windows::ffi::OsStrExt;
    use std::ptr::null_mut;

    #[repr(C)]
    struct PdhFmtCounterValue {
        c_status: u32,
        _pad: u32,
        double_value: f64,
    }

    #[link(name = "pdh")]
    unsafe extern "system" {
        fn PdhOpenQueryW(
            szDataSource: *const u16,
            dwUserData: usize,
            phQuery: *mut *mut std::ffi::c_void,
        ) -> i32;

        fn PdhAddCounterW(
            hQuery: *mut std::ffi::c_void,
            szFullCounterPath: *const u16,
            dwUserData: usize,
            phCounter: *mut *mut std::ffi::c_void,
        ) -> i32;

        fn PdhAddEnglishCounterW(
            hQuery: *mut std::ffi::c_void,
            szFullCounterPath: *const u16,
            dwUserData: usize,
            phCounter: *mut *mut std::ffi::c_void,
        ) -> i32;

        fn PdhCollectQueryData(hQuery: *mut std::ffi::c_void) -> i32;

        fn PdhGetFormattedCounterValue(
            hCounter: *mut std::ffi::c_void,
            dwFormat: u32,
            lpdwType: *mut u32,
            pValue: *mut PdhFmtCounterValue,
        ) -> i32;

        fn PdhCloseQuery(hQuery: *mut std::ffi::c_void) -> i32;
    }

    const PDH_FMT_DOUBLE: u32 = 0x00000200;

    fn to_wide(s: &str) -> Vec<u16> {
        OsStr::new(s)
            .encode_wide()
            .chain(std::iter::once(0))
            .collect()
    }

    pub struct ThermalReader {
        query: *mut std::ffi::c_void,
        counter: *mut std::ffi::c_void,
    }

    unsafe impl Send for ThermalReader {}

    impl ThermalReader {
        pub fn new() -> Option<Self> {
            unsafe {
                let mut query = null_mut();
                let q_res = PdhOpenQueryW(null_mut(), 0, &mut query);
                if q_res != 0 {
                    crate::app_error(&format!("PdhOpenQueryW failed: 0x{:X}", q_res));
                    return None;
                }

                let candidates = [
                    r"\Thermal Zone Information(\_TZ.TZ00)\Temperature",
                    r"\Thermal Zone Information(\_tz.tz00)\Temperature",
                    r"\Thermal Zone Information(*)\Temperature",
                ];

                let mut counter = null_mut();
                let mut added = false;

                for c_path in &candidates {
                    let path = to_wide(c_path);
                    if PdhAddEnglishCounterW(query, path.as_ptr(), 0, &mut counter) == 0 {
                        crate::app_log(&format!("PdhAddEnglishCounterW succeeded for {}", c_path));
                        added = true;
                        break;
                    }
                    if PdhAddCounterW(query, path.as_ptr(), 0, &mut counter) == 0 {
                        crate::app_log(&format!("PdhAddCounterW succeeded for {}", c_path));
                        added = true;
                        break;
                    }
                }

                if !added {
                    crate::app_error("Failed to add thermal counter to PDH query");
                    PdhCloseQuery(query);
                    return None;
                }

                let _ = PdhCollectQueryData(query);
                Some(Self { query, counter })
            }
        }

        pub fn read_celsius(&self) -> Option<u32> {
            unsafe {
                if PdhCollectQueryData(self.query) == 0 {
                    let mut val = PdhFmtCounterValue {
                        c_status: 0,
                        _pad: 0,
                        double_value: 0.0,
                    };
                    let mut val_type = 0;
                    if PdhGetFormattedCounterValue(
                        self.counter,
                        PDH_FMT_DOUBLE,
                        &mut val_type,
                        &mut val,
                    ) == 0
                    {
                        let kelvin = val.double_value;
                        if kelvin > 200.0 && kelvin < 400.0 {
                            let c = kelvin - 273.15;
                            return Some(c.round() as u32);
                        }
                    }
                }
                None
            }
        }
    }

    impl Drop for ThermalReader {
        fn drop(&mut self) {
            unsafe {
                if !self.query.is_null() {
                    PdhCloseQuery(self.query);
                }
            }
        }
    }
}

#[cfg(windows)]
mod win_eventlog {
    use std::ffi::OsStr;
    use std::os::windows::ffi::OsStrExt;
    use std::ptr::null_mut;

    #[link(name = "advapi32")]
    unsafe extern "system" {
        fn RegisterEventSourceW(
            lpUNCServerName: *const u16,
            lpSourceName: *const u16,
        ) -> *mut std::ffi::c_void;

        fn ReportEventW(
            hEventLog: *mut std::ffi::c_void,
            wType: u16,
            wCategory: u16,
            dwEventID: u32,
            lpUserSid: *mut std::ffi::c_void,
            wNumStrings: u16,
            dwDataSize: u32,
            lpStrings: *const *const u16,
            lpRawData: *mut std::ffi::c_void,
        ) -> i32;

        fn DeregisterEventSource(hEventLog: *mut std::ffi::c_void) -> i32;
    }

    const EVENTLOG_INFORMATION_TYPE: u16 = 4;
    const EVENTLOG_ERROR_TYPE: u16 = 1;

    fn to_wide(s: &str) -> Vec<u16> {
        OsStr::new(s)
            .encode_wide()
            .chain(std::iter::once(0))
            .collect()
    }

    pub fn write_event(msg: &str, is_error: bool) {
        unsafe {
            let source = to_wide("Application");
            let handle = RegisterEventSourceW(null_mut(), source.as_ptr());
            if !handle.is_null() {
                let formatted = format!("[KindleDesktopMonitor] {}", msg);
                let wide_msg = to_wide(&formatted);
                let strings = [wide_msg.as_ptr()];
                let event_type = if is_error {
                    EVENTLOG_ERROR_TYPE
                } else {
                    EVENTLOG_INFORMATION_TYPE
                };

                ReportEventW(
                    handle,
                    event_type,
                    0,
                    1000,
                    null_mut(),
                    1,
                    0,
                    strings.as_ptr(),
                    null_mut(),
                );

                DeregisterEventSource(handle);
            }
        }
    }
}

// Global logger combining file and Windows Event Log
static LOG_LOCK: Mutex<()> = Mutex::new(());

const MAX_LOG_SIZE: u64 = 256 * 1024; // 256 KB
const KEEP_LOG_SIZE: usize = 128 * 1024; // 128 KB

fn write_to_log_file(line: &str) {
    if let Ok(_guard) = LOG_LOCK.lock() {
        let _ = std::fs::create_dir_all("logs");
        let log_path = "logs/server.log";

        if let Ok(metadata) = std::fs::metadata(log_path)
            && metadata.len() > MAX_LOG_SIZE
            && let Ok(content) = std::fs::read(log_path)
        {
            let start_pos = if content.len() > KEEP_LOG_SIZE {
                content.len() - KEEP_LOG_SIZE
            } else {
                0
            };
            let clean_start = content[start_pos..]
                .iter()
                .position(|&b| b == b'\n')
                .map(|p| start_pos + p + 1)
                .unwrap_or(start_pos);

            let _ = std::fs::write(log_path, &content[clean_start..]);
        }

        if let Ok(mut f) = OpenOptions::new().create(true).append(true).open(log_path) {
            let _ = f.write_all(line.as_bytes());
        }
    }
}

fn local_timestamp() -> String {
    jiff::Timestamp::now()
        .to_zoned_datetime(jiff::tz::TimeZone::system())
        .strftime("%Y-%m-%d %H:%M:%S")
        .to_string()
}

pub fn app_log(msg: &str) {
    let line = format!("[{}] {}\n", local_timestamp(), msg);
    write_to_log_file(&line);

    #[cfg(windows)]
    win_eventlog::write_event(msg, false);
}

pub fn app_error(msg: &str) {
    let line = format!("[{}] [ERROR] {}\n", local_timestamp(), msg);
    write_to_log_file(&line);

    #[cfg(windows)]
    win_eventlog::write_event(msg, true);
}

// Embedded dashboard HTML
const INDEX_HTML: &str = include_str!("../static/index.html");

#[derive(Debug, Clone, Serialize, Default)]
pub struct DiskInfo {
    pub name: String,
    pub total_gb: f64,
    pub free_gb: f64,
    pub used_gb: f64,
    pub usage_percent: f64,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct NasStats {
    #[serde(rename = "cpuPct")]
    pub cpu_pct: f64,
    #[serde(rename = "systemLoad1")]
    pub system_load1: f64,
    #[serde(rename = "memTotalGb")]
    pub mem_total_gb: f64,
    #[serde(rename = "memUsedGb")]
    pub mem_used_gb: f64,
    #[serde(rename = "memPct")]
    pub mem_pct: f64,
    #[serde(rename = "diskTotalGb")]
    pub disk_total_gb: f64,
    #[serde(rename = "diskUsedGb")]
    pub disk_used_gb: f64,
    #[serde(rename = "diskFreeGb")]
    pub disk_free_gb: f64,
    #[serde(rename = "diskPct")]
    pub disk_pct: f64,
    #[serde(rename = "netInKb")]
    pub net_in_kb: f64,
    #[serde(rename = "netOutKb")]
    pub net_out_kb: f64,
    #[serde(rename = "tempC")]
    pub temp_c: f64,
    #[serde(rename = "hdd1Temp", default)]
    pub hdd1_temp: f64,
    #[serde(rename = "hdd1Status", default)]
    pub hdd1_status: String,
    #[serde(rename = "hdd2Temp", default)]
    pub hdd2_temp: f64,
    #[serde(rename = "hdd2Status", default)]
    pub hdd2_status: String,
    #[serde(default)]
    pub online: bool,
    #[serde(default)]
    pub cpu_history: Vec<f64>,
}

#[derive(Debug, Clone, Deserialize, Default)]
pub struct AppConfig {
    #[serde(default)]
    pub nas: Option<NasConfig>,
    #[serde(default)]
    pub switchbot: Option<SwitchBotConfigFile>,
    #[serde(rename = "ignoredDisks", default)]
    pub ignored_disks: Vec<String>,
}

#[derive(Debug, Clone, Deserialize, Default)]
pub struct NasConfig {
    #[serde(rename = "statsUrl", default)]
    pub stats_url: String,
}

#[derive(Debug, Clone, Deserialize, Default)]
pub struct SwitchBotConfigFile {
    #[serde(default)]
    pub token: String,
    #[serde(default)]
    pub secret: String,
    #[serde(rename = "deviceId", default)]
    pub device_id: String,
    #[serde(rename = "deviceName", default)]
    pub device_name: String,
}

impl AppConfig {
    pub fn load() -> Self {
        let mut cfg = if let Ok(s) = std::fs::read_to_string("config.json") {
            serde_json::from_str::<AppConfig>(&s).unwrap_or_default()
        } else {
            AppConfig::default()
        };

        if cfg.switchbot.is_none()
            && let Ok(s) = std::fs::read_to_string("switchbot.json")
            && let Ok(sb) = serde_json::from_str::<SwitchBotConfigFile>(&s)
        {
            cfg.switchbot = Some(sb);
        }

        if let Ok(env_url) = std::env::var("NAS_STATS_URL")
            && !env_url.trim().is_empty()
        {
            cfg.nas = Some(NasConfig {
                stats_url: env_url.trim().to_string(),
            });
        }

        cfg
    }
}

pub fn is_disk_ignored(vol_name: &str, mount_point: &str, ignored_disks: &[String]) -> bool {
    // Automatically hide Google Drive virtual disks
    if vol_name.to_ascii_lowercase().contains("google drive") {
        return true;
    }
    // Check against user-configured ignored patterns (case-insensitive)
    ignored_disks.iter().any(|pattern| {
        let pat = pattern.trim().to_ascii_lowercase();
        if pat.is_empty() {
            return false;
        }
        vol_name.to_ascii_lowercase().contains(&pat)
            || mount_point.to_ascii_lowercase().starts_with(&pat)
            || mount_point
                .trim_end_matches(['\\', '/'])
                .eq_ignore_ascii_case(pat.trim_end_matches(['\\', '/']))
    })
}

#[derive(Debug, Clone, Serialize, Default)]
pub struct RoomClimate {
    pub online: bool,
    pub temperature: f64,
    pub humidity: u32,
    pub battery: u32,
    pub device_name: String,
    pub updated_at: u64,
    pub temp_history: Vec<f64>,
    pub humidity_history: Vec<u32>,
}

#[derive(Deserialize)]
struct SwitchBotStatusResponse {
    #[serde(rename = "statusCode")]
    pub _status_code: i32,
    pub body: Option<SwitchBotStatusBody>,
}

#[derive(Deserialize)]
struct SwitchBotStatusBody {
    pub temperature: Option<f64>,
    pub humidity: Option<u32>,
    pub battery: Option<u32>,
}

#[derive(Debug, Clone, Serialize, Default)]
pub struct SystemStatus {
    pub server_instance: u64, // Unique timestamp for auto-reload detection
    pub hostname: String,
    pub os: String,
    pub server_ip: String,
    pub server_port: u16,
    pub sys_temp: Option<u32>,
    pub uptime_secs: u64,

    // SwitchBot Climate (Cell 5)
    pub climate: Option<RoomClimate>,

    // Synology NAS (DS223j)
    pub nas: Option<NasStats>,

    // CPU
    pub cpu_usage: f32, // smoothed %
    pub cpu_cores: usize,
    pub cpu_temp: Option<u32>,
    pub cpu_history: Vec<f32>, // 20 points (0..100)

    // GPU
    pub gpu_usage: f32, // smoothed %
    pub gpu_name: String,
    pub vram_used_gb: f64,
    pub vram_total_gb: f64,
    pub gpu_temp: u32,
    pub gpu_history: Vec<f32>, // 20 points (0..100)
    pub gpu_fan: Option<u32>,
    pub gpu_fan_rpm: Option<u32>,

    // RAM
    pub mem_total_gb: f64,
    pub mem_used_gb: f64,
    pub mem_percent: f64,      // smoothed %
    pub mem_history: Vec<f64>, // 20 points (0..100)

    // Network
    pub net_in_kb: f64,  // smoothed KB/s
    pub net_out_kb: f64, // smoothed KB/s
    pub net_in_history: Vec<f64>,
    pub net_out_history: Vec<f64>,

    // All Non-removable Disks (sorted A-Z)
    pub disks: Vec<DiskInfo>,
}

/// Check if the connecting IP is a loopback or private LAN address
fn is_local_or_lan(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(ipv4) => {
            let octets = ipv4.octets();
            ipv4.is_loopback()
                || octets[0] == 10
                || (octets[0] == 172 && (16..=31).contains(&octets[1]))
                || (octets[0] == 192 && octets[1] == 168)
                || (octets[0] == 169 && octets[1] == 254)
        }
        IpAddr::V6(ipv6) => {
            ipv6.is_loopback()
                || ((ipv6.segments()[0] & 0xffc0) == 0xfe80)
                || ((ipv6.segments()[0] & 0xfe00) == 0xfc00)
        }
    }
}

/// Middleware to enforce Local / Private LAN access only
async fn lan_access_middleware(
    ConnectInfo(addr): ConnectInfo<SocketAddr>,
    req: Request,
    next: Next,
) -> Response {
    if !is_local_or_lan(addr.ip()) {
        app_error(&format!(
            "[BLOCKED] Access denied from non-LAN IP: {}",
            addr
        ));
        return (
            StatusCode::FORBIDDEN,
            "403 Forbidden: Access is restricted to local LAN only.",
        )
            .into_response();
    }
    next.run(req).await
}

/// Serve dashboard index page
async fn serve_index() -> impl IntoResponse {
    (
        [
            (
                header::CONTENT_TYPE,
                HeaderValue::from_static("text/html; charset=utf-8"),
            ),
            (
                header::CACHE_CONTROL,
                HeaderValue::from_static("no-cache, no-store, must-revalidate"),
            ),
        ],
        Html(INDEX_HTML),
    )
}

/// Serve recent logs
async fn serve_logs() -> impl IntoResponse {
    let content = std::fs::read_to_string("logs/server.log")
        .unwrap_or_else(|_| "No logs recorded yet.".to_string());
    (
        [
            (
                header::CONTENT_TYPE,
                HeaderValue::from_static("text/plain; charset=utf-8"),
            ),
            (
                header::CACHE_CONTROL,
                HeaderValue::from_static("no-store, no-cache, must-revalidate"),
            ),
        ],
        content,
    )
}

static LAST_TELEMETRY: Mutex<Option<String>> = Mutex::new(None);

/// Serve status API endpoint
async fn serve_status(
    axum::extract::State(state): axum::extract::State<Arc<RwLock<SystemStatus>>>,
    axum::extract::Query(params): axum::extract::Query<std::collections::HashMap<String, String>>,
) -> impl IntoResponse {
    if let (Some(win_h), Some(scr_h)) = (params.get("winH"), params.get("scrH")) {
        let tele_str = format!(
            "win: {}x{}, docClient: {}x{}, scroll: {}x{}, sTop={}, sLeft={}, rot={}",
            params.get("winW").unwrap_or(&"-".to_string()),
            win_h,
            params.get("docW").unwrap_or(&"-".to_string()),
            params.get("docH").unwrap_or(&"-".to_string()),
            params.get("scrW").unwrap_or(&"-".to_string()),
            scr_h,
            params.get("sTop").unwrap_or(&"0".to_string()),
            params.get("sLeft").unwrap_or(&"0".to_string()),
            params.get("rot").unwrap_or(&"-".to_string()),
        );

        let mut should_log = false;
        if let Ok(mut last) = LAST_TELEMETRY.lock()
            && last.as_deref() != Some(&tele_str)
        {
            *last = Some(tele_str.clone());
            should_log = true;
        }
        if should_log {
            app_log(&format!("[Kindle Telemetry] {}", tele_str));
        }
    }
    let status = state.read().await.clone();
    (
        [(
            header::CACHE_CONTROL,
            HeaderValue::from_static("no-store, no-cache, must-revalidate"),
        )],
        Json(status),
    )
}

/// Ensure working directory is always set to workspace root regardless of how the executable was invoked
fn ensure_workspace_dir() {
    if let Ok(exe_path) = std::env::current_exe()
        && let Some(exe_dir) = exe_path.parent()
    {
        if (exe_dir.ends_with("release") || exe_dir.ends_with("debug"))
            && let Some(target_dir) = exe_dir.parent()
            && let Some(root_dir) = target_dir.parent()
        {
            let _ = std::env::set_current_dir(root_dir);
            return;
        }
        let _ = std::env::set_current_dir(exe_dir);
    }
}

#[tokio::main]
async fn main() {
    ensure_workspace_dir();

    let args: Vec<String> = std::env::args().collect();
    if args.len() > 1 {
        match args[1].as_str() {
            "--register-startup" => {
                let exe = std::env::current_exe()
                    .map(|p| p.to_string_lossy().to_string())
                    .unwrap_or_default();
                let cmd = format!(
                    "Set-ItemProperty -Path 'HKCU:\\Software\\Microsoft\\Windows\\CurrentVersion\\Run' -Name 'KindleDesktopMonitor' -Value '{}'",
                    exe
                );
                let status = std::process::Command::new("powershell")
                    .args(["-NoProfile", "-Command", &cmd])
                    .status();
                if status.map(|s| s.success()).unwrap_or(false) {
                    println!(
                        "[OK] Successfully registered KindleDesktopMonitor to Windows Startup (Registry)."
                    );
                } else {
                    eprintln!("[ERROR] Failed to register to Windows Startup.");
                }
                return;
            }
            "--unregister-startup" => {
                let cmd = "Remove-ItemProperty -Path 'HKCU:\\Software\\Microsoft\\Windows\\CurrentVersion\\Run' -Name 'KindleDesktopMonitor' -ErrorAction SilentlyContinue";
                let status = std::process::Command::new("powershell")
                    .args(["-NoProfile", "-Command", cmd])
                    .status();
                if status.map(|s| s.success()).unwrap_or(false) {
                    println!(
                        "[OK] Successfully unregistered KindleDesktopMonitor from Windows Startup."
                    );
                } else {
                    eprintln!("[ERROR] Failed to unregister from Windows Startup.");
                }
                return;
            }
            "--status-startup" => {
                let cmd = "(Get-ItemProperty -Path 'HKCU:\\Software\\Microsoft\\Windows\\CurrentVersion\\Run' -Name 'KindleDesktopMonitor' -ErrorAction SilentlyContinue).KindleDesktopMonitor";
                let output = std::process::Command::new("powershell")
                    .args(["-NoProfile", "-Command", cmd])
                    .output();
                let val = output
                    .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
                    .unwrap_or_default();
                if !val.is_empty() {
                    println!("KindleDesktopMonitor startup: ENABLED -> {}", val);
                } else {
                    println!("KindleDesktopMonitor startup: DISABLED");
                }
                return;
            }
            _ => {}
        }
    }

    let port: u16 = std::env::var("PORT")
        .ok()
        .and_then(|p| p.parse().ok())
        .unwrap_or(28080);

    let local_ip = local_ip_address::local_ip()
        .map(|ip| ip.to_string())
        .unwrap_or_else(|_| "127.0.0.1".to_string());

    let instance_id = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);

    app_log(&format!(
        "Server started. Instance ID: {}, Port: {}, LAN IP: {}",
        instance_id, port, local_ip
    ));

    let shared_status = Arc::new(RwLock::new(SystemStatus {
        server_instance: instance_id,
        server_ip: local_ip.clone(),
        server_port: port,
        ..Default::default()
    }));

    let app_config = AppConfig::load();

    // Background NAS polling task (samples every 5s, 20 points = 100s)
    if let Some(nas_url) = app_config.nas.as_ref().map(|n| n.stats_url.clone())
        && !nas_url.trim().is_empty()
    {
        let status_for_nas = Arc::clone(&shared_status);
        tokio::spawn(async move {
            app_log(&format!("NAS polling task started for {}", nas_url));

            let client = reqwest::Client::builder()
                .timeout(Duration::from_secs(4))
                .build()
                .unwrap_or_default();

            const HIST_LEN: usize = 20;
            let mut cpu_hist: VecDeque<f64> = VecDeque::from(vec![0.0; HIST_LEN]);
            let mut last_nas_stats: Option<NasStats> = None;

            loop {
                let resp = client.get(&nas_url).send().await;
                let mut success = false;

                if let Ok(res) = resp
                    && let Ok(mut stats) = res.json::<NasStats>().await
                {
                    stats.online = true;
                    cpu_hist.push_back(stats.cpu_pct);
                    if cpu_hist.len() > HIST_LEN {
                        cpu_hist.pop_front();
                    }
                    stats.cpu_history = cpu_hist.iter().copied().collect();
                    last_nas_stats = Some(stats.clone());

                    let mut st = status_for_nas.write().await;
                    st.nas = Some(stats);
                    success = true;
                }

                if !success {
                    let mut st = status_for_nas.write().await;
                    if let Some(ref mut st_nas) = st.nas {
                        st_nas.online = false;
                    } else if let Some(ref mut prev) = last_nas_stats {
                        prev.online = false;
                        st.nas = Some(prev.clone());
                    }
                }

                tokio::time::sleep(Duration::from_secs(5)).await;
            }
        });
    }

    // Background SwitchBot polling task (samples every 30s)
    if let Some(config) = app_config.switchbot {
        let status_for_sb = Arc::clone(&shared_status);
        tokio::spawn(async move {
            app_log(&format!(
                "SwitchBot polling task started for device {} ({})",
                config.device_id, config.device_name
            ));

            let client = reqwest::Client::builder()
                .timeout(Duration::from_secs(10))
                .build()
                .unwrap_or_default();

            const HIST_LEN: usize = 20;
            const HIST_INTERVAL_SECS: u64 = 180; // 3 minutes per point, 20 points = 60 minutes
            let mut temp_hist: VecDeque<f64> = VecDeque::with_capacity(HIST_LEN);
            let mut hum_hist: VecDeque<u32> = VecDeque::with_capacity(HIST_LEN);
            let mut last_hist_record = Instant::now();

            loop {
                let t = jiff::Timestamp::now().as_millisecond().to_string();
                let nonce = format!("{}-{}", t, std::process::id());
                let sign_data = format!("{}{}{}", config.token, t, nonce);

                let mut signature = String::new();
                if let Ok(mut mac) = HmacSha256::new_from_slice(config.secret.as_bytes()) {
                    mac.update(sign_data.as_bytes());
                    let result = mac.finalize().into_bytes();
                    signature = base64::engine::general_purpose::STANDARD.encode(result);
                }

                let url = format!(
                    "https://api.switch-bot.com/v1.1/devices/{}/status",
                    config.device_id
                );
                let resp = client
                    .get(&url)
                    .header("Authorization", &config.token)
                    .header("sign", signature)
                    .header("t", &t)
                    .header("nonce", &nonce)
                    .header("Content-Type", "application/json")
                    .send()
                    .await;

                let mut updated = false;
                if let Ok(res) = resp
                    && let Ok(body) = res.json::<SwitchBotStatusResponse>().await
                    && let Some(b) = body.body
                    && let (Some(temp), Some(hum)) = (b.temperature, b.humidity)
                {
                    if temp_hist.is_empty() {
                        for _ in 0..HIST_LEN {
                            temp_hist.push_back(temp);
                            hum_hist.push_back(hum);
                        }
                        last_hist_record = Instant::now();
                    } else if last_hist_record.elapsed() >= Duration::from_secs(HIST_INTERVAL_SECS)
                    {
                        temp_hist.push_back(temp);
                        if temp_hist.len() > HIST_LEN {
                            temp_hist.pop_front();
                        }
                        hum_hist.push_back(hum);
                        if hum_hist.len() > HIST_LEN {
                            hum_hist.pop_front();
                        }
                        last_hist_record = Instant::now();
                    }

                    let now_epoch = SystemTime::now()
                        .duration_since(UNIX_EPOCH)
                        .map(|d| d.as_secs())
                        .unwrap_or(0);

                    let mut st = status_for_sb.write().await;
                    st.climate = Some(RoomClimate {
                        online: true,
                        temperature: temp,
                        humidity: hum,
                        battery: b.battery.unwrap_or(0),
                        device_name: if config.device_name.is_empty() {
                            "SwitchBot Meter".to_string()
                        } else {
                            config.device_name.clone()
                        },
                        updated_at: now_epoch,
                        temp_history: temp_hist.iter().copied().collect(),
                        humidity_history: hum_hist.iter().copied().collect(),
                    });
                    updated = true;
                }

                if !updated {
                    let mut st = status_for_sb.write().await;
                    if let Some(ref mut cl) = st.climate {
                        cl.online = false;
                    }
                }

                tokio::time::sleep(Duration::from_secs(30)).await;
            }
        });
    }

    // Background monitoring task (samples every 1s, computes 15s moving average)
    let status_clone = Arc::clone(&shared_status);
    let local_ip_clone = local_ip.clone();
    let ignored_disks = app_config.ignored_disks.clone();
    tokio::spawn(async move {
        let mut sys = System::new_all();
        let mut disks = Disks::new_with_refreshed_list();
        let mut networks = sysinfo::Networks::new_with_refreshed_list();
        let mut components = Components::new_with_refreshed_list();
        let nvml = nvml_wrapper::Nvml::init().ok();
        #[cfg(windows)]
        let thermal_reader = win_thermal::ThermalReader::new();

        let hostname = System::host_name().unwrap_or_else(|| "PC".to_string());
        let os_str = format!(
            "{} {}",
            System::name().unwrap_or_default(),
            System::os_version().unwrap_or_default()
        )
        .trim()
        .to_string();

        let cpu_cores = sys.cpus().len();

        let gpu_name = if let Some(ref n) = nvml {
            n.device_by_index(0)
                .and_then(|d| d.name())
                .unwrap_or_else(|_| "NVIDIA GPU".to_string())
        } else {
            "GPU".to_string()
        };

        const SMOOTH_WINDOW: usize = 15;
        const HIST_LEN: usize = 20;

        let mut cpu_smooth: VecDeque<f32> = VecDeque::with_capacity(SMOOTH_WINDOW);
        let mut mem_smooth: VecDeque<f64> = VecDeque::with_capacity(SMOOTH_WINDOW);
        let mut gpu_smooth: VecDeque<f32> = VecDeque::with_capacity(SMOOTH_WINDOW);
        let mut net_in_smooth: VecDeque<f64> = VecDeque::with_capacity(SMOOTH_WINDOW);
        let mut net_out_smooth: VecDeque<f64> = VecDeque::with_capacity(SMOOTH_WINDOW);

        let mut cpu_hist: VecDeque<f32> = VecDeque::from(vec![0.0; HIST_LEN]);
        let mut mem_hist: VecDeque<f64> = VecDeque::from(vec![0.0; HIST_LEN]);
        let mut gpu_hist: VecDeque<f32> = VecDeque::from(vec![0.0; HIST_LEN]);
        let mut net_in_hist: VecDeque<f64> = VecDeque::from(vec![0.0; HIST_LEN]);
        let mut net_out_hist: VecDeque<f64> = VecDeque::from(vec![0.0; HIST_LEN]);

        let mut second_counter: u64 = 0;

        loop {
            sys.refresh_cpu_usage();
            sys.refresh_memory();
            disks.refresh(true);
            networks.refresh(true);
            components.refresh(true);

            // CPU / Thermal Zone Temperature (PDH native on Windows)
            #[cfg(windows)]
            let cpu_temp: Option<u32> = thermal_reader
                .as_ref()
                .and_then(|t| t.read_celsius())
                .or_else(|| {
                    components
                        .iter()
                        .find_map(|c| c.temperature().map(|t| t.round() as u32))
                });
            #[cfg(not(windows))]
            let cpu_temp: Option<u32> = components
                .iter()
                .find_map(|c| c.temperature().map(|t| t.round() as u32));

            // 1. CPU
            let instant_cpu = sys.global_cpu_usage();
            cpu_smooth.push_back(instant_cpu);
            if cpu_smooth.len() > SMOOTH_WINDOW {
                cpu_smooth.pop_front();
            }
            let cpu_avg = cpu_smooth.iter().sum::<f32>() / cpu_smooth.len() as f32;

            // 2. RAM
            let total_mem_bytes = sys.total_memory();
            let used_mem_bytes = sys.used_memory();
            let total_mem_gb = total_mem_bytes as f64 / 1_073_741_824.0;
            let used_mem_gb = used_mem_bytes as f64 / 1_073_741_824.0;
            let instant_mem_pct = if total_mem_bytes > 0 {
                (used_mem_bytes as f64 / total_mem_bytes as f64) * 100.0
            } else {
                0.0
            };
            mem_smooth.push_back(instant_mem_pct);
            if mem_smooth.len() > SMOOTH_WINDOW {
                mem_smooth.pop_front();
            }
            let mem_avg = mem_smooth.iter().sum::<f64>() / mem_smooth.len() as f64;

            // 3. GPU
            let mut instant_gpu = 0.0f32;
            let mut vram_used_gb = 0.0f64;
            let mut vram_total_gb = 0.0f64;
            let mut gpu_temp = 0u32;
            let mut gpu_fan: Option<u32> = None;
            let mut gpu_fan_rpm: Option<u32> = None;
            if let Some(ref n) = nvml
                && let Ok(dev) = n.device_by_index(0)
            {
                if let Ok(util) = dev.utilization_rates() {
                    instant_gpu = util.gpu as f32;
                }
                if let Ok(mem) = dev.memory_info() {
                    vram_used_gb = mem.used as f64 / 1_073_741_824.0;
                    vram_total_gb = mem.total as f64 / 1_073_741_824.0;
                }
                if let Ok(temp) =
                    dev.temperature(nvml_wrapper::enum_wrappers::device::TemperatureSensor::Gpu)
                {
                    gpu_temp = temp;
                }
                if let Ok(rpm) = dev.fan_speed_rpm(0) {
                    gpu_fan_rpm = Some(rpm);
                }
                if let Ok(fan) = dev.fan_speed(0) {
                    gpu_fan = Some(fan);
                }
            }
            gpu_smooth.push_back(instant_gpu);
            if gpu_smooth.len() > SMOOTH_WINDOW {
                gpu_smooth.pop_front();
            }
            let gpu_avg = gpu_smooth.iter().sum::<f32>() / gpu_smooth.len() as f32;

            // 4. Network
            let mut total_rx_bytes = 0u64;
            let mut total_tx_bytes = 0u64;
            for (iface, data) in &networks {
                if !iface.to_lowercase().contains("loopback") {
                    total_rx_bytes += data.received();
                    total_tx_bytes += data.transmitted();
                }
            }
            let instant_rx_kb = total_rx_bytes as f64 / 1024.0;
            let instant_tx_kb = total_tx_bytes as f64 / 1024.0;
            net_in_smooth.push_back(instant_rx_kb);
            if net_in_smooth.len() > SMOOTH_WINDOW {
                net_in_smooth.pop_front();
            }
            let net_in_avg = net_in_smooth.iter().sum::<f64>() / net_in_smooth.len() as f64;

            net_out_smooth.push_back(instant_tx_kb);
            if net_out_smooth.len() > SMOOTH_WINDOW {
                net_out_smooth.pop_front();
            }
            let net_out_avg = net_out_smooth.iter().sum::<f64>() / net_out_smooth.len() as f64;

            second_counter += 1;

            // PC history sampling: 1 data point = 5 seconds, total 20 points = 100 seconds
            if second_counter.is_multiple_of(5) {
                cpu_hist.push_back(cpu_avg);
                if cpu_hist.len() > HIST_LEN {
                    cpu_hist.pop_front();
                }

                mem_hist.push_back(mem_avg);
                if mem_hist.len() > HIST_LEN {
                    mem_hist.pop_front();
                }

                gpu_hist.push_back(gpu_avg);
                if gpu_hist.len() > HIST_LEN {
                    gpu_hist.pop_front();
                }

                net_in_hist.push_back(net_in_avg);
                if net_in_hist.len() > HIST_LEN {
                    net_in_hist.pop_front();
                }

                net_out_hist.push_back(net_out_avg);
                if net_out_hist.len() > HIST_LEN {
                    net_out_hist.pop_front();
                }
            }

            // 5. Disks (all non-removable, sorted by name A-Z)
            let mut disk_list = Vec::new();
            for disk in disks.list() {
                if disk.is_removable() {
                    continue;
                }
                let total = disk.total_space();
                if total == 0 {
                    continue;
                }
                let free = disk.available_space();
                let used = total.saturating_sub(free);
                let total_gb = total as f64 / 1_073_741_824.0;
                let free_gb = free as f64 / 1_073_741_824.0;
                let used_gb = used as f64 / 1_073_741_824.0;
                let usage_pct = (used as f64 / total as f64) * 100.0;
                let vol_name = disk.name().to_string_lossy();
                let mount_point = disk.mount_point().to_string_lossy();
                if is_disk_ignored(&vol_name, &mount_point, &ignored_disks) {
                    continue;
                }
                let name = mount_point.to_string();

                disk_list.push(DiskInfo {
                    name,
                    total_gb,
                    free_gb,
                    used_gb,
                    usage_percent: usage_pct,
                });
            }
            disk_list.sort_by_key(|a| a.name.to_uppercase());

            // Write into shared state
            {
                let mut lock = status_clone.write().await;
                lock.server_instance = instance_id;
                lock.hostname = hostname.clone();
                lock.os = os_str.clone();
                lock.server_ip = local_ip_clone.clone();
                lock.server_port = port;
                lock.sys_temp = cpu_temp;
                lock.uptime_secs = System::uptime();

                lock.cpu_usage = cpu_avg;
                lock.cpu_cores = cpu_cores;
                lock.cpu_temp = cpu_temp;
                lock.cpu_history = cpu_hist.iter().copied().collect();

                lock.gpu_usage = gpu_avg;
                lock.gpu_name = gpu_name.clone();
                lock.vram_used_gb = vram_used_gb;
                lock.vram_total_gb = vram_total_gb;
                lock.gpu_temp = gpu_temp;
                lock.gpu_history = gpu_hist.iter().copied().collect();
                lock.gpu_fan = gpu_fan;
                lock.gpu_fan_rpm = gpu_fan_rpm;

                lock.mem_total_gb = total_mem_gb;
                lock.mem_used_gb = used_mem_gb;
                lock.mem_percent = mem_avg;
                lock.mem_history = mem_hist.iter().copied().collect();

                lock.net_in_kb = net_in_avg;
                lock.net_out_kb = net_out_avg;
                lock.net_in_history = net_in_hist.iter().copied().collect();
                lock.net_out_history = net_out_hist.iter().copied().collect();

                lock.disks = disk_list;
            }

            tokio::time::sleep(Duration::from_secs(1)).await;
        }
    });

    // Build Axum Router
    let app = Router::new()
        .route("/", get(serve_index))
        .route("/api/status", get(serve_status))
        .route("/api/logs", get(serve_logs))
        .layer(middleware::from_fn(lan_access_middleware))
        .with_state(shared_status);

    let bind_addr = SocketAddr::from(([0, 0, 0, 0], port));
    let listener = match tokio::net::TcpListener::bind(bind_addr).await {
        Ok(l) => l,
        Err(e) => {
            app_error(&format!(
                "Failed to bind TCP listener on {}: {}",
                bind_addr, e
            ));
            std::process::exit(1);
        }
    };

    app_log(&format!(
        "Server listening on {} (LAN: {})",
        bind_addr, local_ip
    ));

    if let Err(e) = axum::serve(
        listener,
        app.into_make_service_with_connect_info::<SocketAddr>(),
    )
    .await
    {
        app_error(&format!("Server error: {}", e));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_is_disk_ignored() {
        assert!(is_disk_ignored("Google Drive", "R:\\", &[]));
        assert!(is_disk_ignored("google drive", "Z:\\", &[]));
        assert!(!is_disk_ignored("", "G:\\", &[]));
        assert!(is_disk_ignored("My Google Drive Backup", "X:\\", &[]));
        assert!(!is_disk_ignored("", "C:\\", &[]));
        assert!(!is_disk_ignored("Local Disk", "D:\\", &[]));
        assert!(is_disk_ignored("", "D:\\", &["D:".to_string()]));
        assert!(is_disk_ignored(
            "Backup Drive",
            "E:\\",
            &["backup".to_string()]
        ));
    }
    #[test]
    fn test_nvml_rpm() {
        if let Ok(nvml) = nvml_wrapper::Nvml::init()
            && let Ok(dev) = nvml.device_by_index(0)
        {
            let _ = dev.fan_speed_rpm(0);
        }
    }
}
