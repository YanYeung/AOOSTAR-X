use windows_sys::Win32::Foundation::{FILETIME, SYSTEMTIME};
use windows_sys::Win32::System::SystemInformation::{
    GetLocalTime, GlobalMemoryStatusEx, MEMORYSTATUSEX,
};
use windows_sys::Win32::System::Threading::GetSystemTimes;

#[derive(Debug, Clone)]
pub struct CpuHistory {
    buf: [f32; 60],
    head: usize,
    len: usize,
}

impl Default for CpuHistory {
    fn default() -> Self {
        Self {
            buf: [0.0; 60],
            head: 0,
            len: 0,
        }
    }
}

impl CpuHistory {
    pub fn push(&mut self, value: f32) {
        let clamped = value.clamp(0.0, 100.0);
        if self.len < 60 {
            self.buf[self.len] = clamped;
            self.len += 1;
        } else {
            self.buf[self.head] = clamped;
            self.head = (self.head + 1) % 60;
        }
    }

    pub fn ordered(&self) -> Vec<f32> {
        let mut out = Vec::with_capacity(self.len);
        if self.len < 60 {
            out.extend_from_slice(&self.buf[..self.len]);
        } else {
            out.extend_from_slice(&self.buf[self.head..]);
            out.extend_from_slice(&self.buf[..self.head]);
        }
        out
    }
}

#[derive(Debug, Clone)]
pub struct SysMetricsSnapshot {
    pub cpu_percent: f32,
    pub mem_percent: f32,
    pub mem_used_gb: f32,
    pub mem_total_gb: f32,
    pub time_hhmmss: String,
    pub date_weekday: String,
    pub cpu_history: Vec<f32>,
}

impl Default for SysMetricsSnapshot {
    fn default() -> Self {
        Self {
            cpu_percent: 0.0,
            mem_percent: 0.0,
            mem_used_gb: 0.0,
            mem_total_gb: 0.0,
            time_hhmmss: "--:--:--".to_string(),
            date_weekday: "----/--/--".to_string(),
            cpu_history: Vec::new(),
        }
    }
}

#[inline]
fn filetime_to_u64(ft: FILETIME) -> u64 {
    ((ft.dwHighDateTime as u64) << 32) | (ft.dwLowDateTime as u64)
}

pub fn compute_cpu_percent(prev: (u64, u64, u64), curr: (u64, u64, u64)) -> f32 {
    let d_idle = curr.0.saturating_sub(prev.0);
    let d_kernel = curr.1.saturating_sub(prev.1);
    let d_user = curr.2.saturating_sub(prev.2);
    let d_total = d_kernel.saturating_add(d_user);
    if d_total == 0 {
        return 0.0;
    }
    let busy = d_total.saturating_sub(d_idle) as f64;
    ((busy * 100.0) / d_total as f64).clamp(0.0, 100.0) as f32
}

fn weekday_zh(dow: u16) -> &'static str {
    match dow {
        0 => "周日",
        1 => "周一",
        2 => "周二",
        3 => "周三",
        4 => "周四",
        5 => "周五",
        6 => "周六",
        _ => "",
    }
}

pub fn read_local_time_strings() -> (String, String) {
    let mut st: SYSTEMTIME = unsafe { std::mem::zeroed() };
    unsafe { GetLocalTime(&mut st) };
    let hhmmss = format!("{:02}:{:02}:{:02}", st.wHour, st.wMinute, st.wSecond);
    let date_wd = format!(
        "{:04}-{:02}-{:02} {}",
        st.wYear,
        st.wMonth,
        st.wDay,
        weekday_zh(st.wDayOfWeek)
    );
    (hhmmss, date_wd)
}

pub fn read_memory_status() -> (f32, f32, f32) {
    let mut ms: MEMORYSTATUSEX = unsafe { std::mem::zeroed() };
    ms.dwLength = std::mem::size_of::<MEMORYSTATUSEX>() as u32;
    if unsafe { GlobalMemoryStatusEx(&mut ms) } == 0 {
        return (0.0, 0.0, 0.0);
    }
    let total = ms.ullTotalPhys as f64;
    let avail = ms.ullAvailPhys as f64;
    let used = (total - avail).max(0.0);
    let gib = 1024.0 * 1024.0 * 1024.0;
    let pct = if total > 0.0 {
        ((used * 100.0) / total).clamp(0.0, 100.0) as f32
    } else {
        0.0
    };
    (pct, (used / gib) as f32, (total / gib) as f32)
}

pub struct SysMetricsSampler {
    prev_times: Option<(u64, u64, u64)>,
    history: CpuHistory,
}

impl Default for SysMetricsSampler {
    fn default() -> Self {
        Self::new()
    }
}

impl SysMetricsSampler {
    pub fn new() -> Self {
        let mut s = Self {
            prev_times: None,
            history: CpuHistory::default(),
        };
        s.prev_times = Self::read_raw_cpu_times();
        s
    }

    fn read_raw_cpu_times() -> Option<(u64, u64, u64)> {
        let mut idle: FILETIME = unsafe { std::mem::zeroed() };
        let mut kernel: FILETIME = unsafe { std::mem::zeroed() };
        let mut user: FILETIME = unsafe { std::mem::zeroed() };
        let ok = unsafe { GetSystemTimes(&mut idle, &mut kernel, &mut user) };
        if ok == 0 {
            None
        } else {
            Some((
                filetime_to_u64(idle),
                filetime_to_u64(kernel),
                filetime_to_u64(user),
            ))
        }
    }

    pub fn sample(&mut self) -> SysMetricsSnapshot {
        let cpu_percent = match (self.prev_times, Self::read_raw_cpu_times()) {
            (Some(prev), Some(curr)) => {
                self.prev_times = Some(curr);
                compute_cpu_percent(prev, curr)
            }
            (None, Some(curr)) => {
                self.prev_times = Some(curr);
                0.0
            }
            _ => 0.0,
        };
        self.history.push(cpu_percent);
        let (mem_percent, mem_used_gb, mem_total_gb) = read_memory_status();
        let (time_hhmmss, date_weekday) = read_local_time_strings();

        SysMetricsSnapshot {
            cpu_percent,
            mem_percent,
            mem_used_gb,
            mem_total_gb,
            time_hhmmss,
            date_weekday,
            cpu_history: self.history.ordered(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_cpu_delta_calculation() {
        assert_eq!(compute_cpu_percent((100, 200, 100), (100, 200, 100)), 0.0);
        // kernel delta=300, user delta=100 => total=400, idle delta=100 => busy=300 => 75%
        let pct = compute_cpu_percent((100, 500, 200), (200, 800, 300));
        assert!((pct - 75.0).abs() < 0.01);
    }

    #[test]
    fn test_cpu_history_ring_buffer() {
        let mut h = CpuHistory::default();
        for i in 0..75 {
            h.push(i as f32);
        }
        let ord = h.ordered();
        assert_eq!(ord.len(), 60);
        assert_eq!(ord[0], 15.0);
        assert_eq!(ord[59], 74.0);
    }

    #[test]
    fn test_live_memory_and_local_time_read() {
        let (pct, used, total) = read_memory_status();
        assert!(total > 0.5);
        assert!(used >= 0.0 && used <= total + 0.1);
        assert!((0.0..=100.0).contains(&pct));

        let (hhmmss, date_wd) = read_local_time_strings();
        assert_eq!(hhmmss.len(), 8);
        assert!(date_wd.contains('-'));
    }
}
