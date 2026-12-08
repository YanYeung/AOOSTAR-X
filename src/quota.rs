use crate::config::QUOTA_AGY_CMD_TIMEOUT_MS;
use serde_json::Value;
use std::fs::{self, File};
use std::io::{Read, Seek, SeekFrom};
use std::os::windows::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

const CREATE_NO_WINDOW: u32 = 0x0800_0000;
const CODEX_TAIL_READ_BYTES: u64 = 512 * 1024;
const CODEX_MAX_SCAN_FILES: usize = 5;
const CODEX_MAX_SCAN_DAYS: usize = 5;

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct QuotaBucket {
    pub remaining_pct: f32,
    pub reset_unix_secs: Option<i64>,
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct AgentQuota {
    pub five_hour: Option<QuotaBucket>,
    pub weekly: Option<QuotaBucket>,
    pub stale: bool,
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct QuotaSnapshot {
    pub codex: AgentQuota,
    pub antigravity: AgentQuota,
}

pub fn now_unix_secs() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

/// Minimal RFC3339 UTC timestamp parser (`YYYY-MM-DDTHH:MM:SS[.frac]Z`).
/// Returns None for unparseable strings or Unix epoch placeholders (`<= 1970-01-02`).
pub fn parse_rfc3339_utc_secs(s: &str) -> Option<i64> {
    let s = s.trim();
    if s.len() < 20 || !s.ends_with('Z') {
        return None;
    }
    let bytes = s.as_bytes();
    if bytes[4] != b'-' || bytes[7] != b'-' || (bytes[10] != b'T' && bytes[10] != b't') {
        return None;
    }
    if bytes[13] != b':' || bytes[16] != b':' {
        return None;
    }
    let year: i64 = s[0..4].parse().ok()?;
    let month: i64 = s[5..7].parse().ok()?;
    let day: i64 = s[8..10].parse().ok()?;
    let hour: i64 = s[11..13].parse().ok()?;
    let min: i64 = s[14..16].parse().ok()?;
    let sec: i64 = s[17..19].parse().ok()?;

    if !(1970..=2200).contains(&year)
        || !(1..=12).contains(&month)
        || !(1..=31).contains(&day)
        || !(0..=23).contains(&hour)
        || !(0..=59).contains(&min)
        || !(0..=60).contains(&sec)
    {
        return None;
    }

    let days = days_from_civil(year, month, day);
    let secs = days * 86_400 + hour * 3_600 + min * 60 + sec;
    if secs <= 86_400 {
        None
    } else {
        Some(secs)
    }
}

/// Howard Hinnant's civil-to-days algorithm (days since 1970-01-01).
fn days_from_civil(year: i64, month: i64, day: i64) -> i64 {
    let y = year - if month <= 2 { 1 } else { 0 };
    let era = if y >= 0 { y } else { y - 399 } / 400;
    let yoe = y - era * 400;
    let m = month + if month > 2 { -3 } else { 9 };
    let doy = (153 * m + 2) / 5 + day - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

/// Parse `agy usage --json` output and extract the Gemini Models group (5h & weekly).
pub fn parse_antigravity_usage_json(raw: &str) -> Result<AgentQuota, String> {
    let root: Value =
        serde_json::from_str(raw).map_err(|e| format!("invalid agy usage json: {e}"))?;

    let groups = root
        .pointer("/command/data/groups")
        .and_then(Value::as_array)
        .ok_or_else(|| "missing command.data.groups".to_string())?;

    if groups.is_empty() {
        return Err("empty quota groups".to_string());
    }

    let gemini_group = groups
        .iter()
        .find(|g| {
            let name_match = g
                .get("name")
                .and_then(Value::as_str)
                .map(|n| n.to_ascii_lowercase().contains("gemini"))
                .unwrap_or(false);
            let bucket_match = g
                .get("buckets")
                .and_then(Value::as_array)
                .map(|bs| {
                    bs.iter().any(|b| {
                        b.get("id")
                            .and_then(Value::as_str)
                            .map(|id| id.to_ascii_lowercase().starts_with("gemini-"))
                            .unwrap_or(false)
                    })
                })
                .unwrap_or(false);
            name_match || bucket_match
        })
        .or_else(|| groups.first())
        .ok_or_else(|| "no quota group found".to_string())?;

    let buckets = gemini_group
        .get("buckets")
        .and_then(Value::as_array)
        .ok_or_else(|| "missing buckets array".to_string())?;

    let mut out = AgentQuota::default();
    for b in buckets {
        let Some(frac) = b.get("remaining_fraction").and_then(Value::as_f64) else {
            continue;
        };
        let remaining_pct = (frac * 100.0).clamp(0.0, 100.0) as f32;
        let reset_unix_secs = b
            .get("reset_time")
            .and_then(Value::as_str)
            .and_then(parse_rfc3339_utc_secs);
        let bucket = QuotaBucket {
            remaining_pct,
            reset_unix_secs,
        };

        let window = b
            .get("window")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_ascii_lowercase();
        let id = b
            .get("id")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_ascii_lowercase();

        if window == "5h" || id.ends_with("-5h") || id.contains("5h") {
            out.five_hour = Some(bucket);
        } else if window == "weekly" || id.ends_with("-weekly") || id.contains("weekly") {
            out.weekly = Some(bucket);
        }
    }

    if out.five_hour.is_none() && out.weekly.is_none() {
        return Err("no 5h or weekly bucket in agy usage response".to_string());
    }
    Ok(out)
}

fn resolve_agy_candidates() -> Vec<PathBuf> {
    let mut out = vec![PathBuf::from("agy")];
    if let Ok(local_app_data) = std::env::var("LOCALAPPDATA") {
        let p = PathBuf::from(local_app_data).join("agy").join("bin").join("agy.exe");
        if p.exists() {
            out.push(p);
        }
    }
    out
}

pub fn fetch_antigravity_quota(shutdown: &Arc<AtomicBool>) -> Result<AgentQuota, String> {
    let candidates = resolve_agy_candidates();
    let mut last_err = String::from("agy executable not found");

    for exe in candidates {
        let mut child = match Command::new(&exe)
            .args(["usage", "--json"])
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .creation_flags(CREATE_NO_WINDOW)
            .spawn()
        {
            Ok(c) => c,
            Err(e) => {
                last_err = format!("spawn {}: {e}", exe.display());
                continue;
            }
        };

        let stdout_handle = child.stdout.take().map(|mut out_pipe| {
            std::thread::spawn(move || {
                let mut buf = Vec::with_capacity(4096);
                let _ = out_pipe.read_to_end(&mut buf);
                buf
            })
        });

        let deadline = Instant::now() + Duration::from_millis(QUOTA_AGY_CMD_TIMEOUT_MS);
        let status = loop {
            if shutdown.load(Ordering::Relaxed) {
                let _ = child.kill();
                let _ = child.wait();
                if let Some(h) = stdout_handle {
                    let _ = h.join();
                }
                return Err("shutdown requested".to_string());
            }
            match child.try_wait() {
                Ok(Some(st)) => break Ok(st),
                Ok(None) => {
                    if Instant::now() >= deadline {
                        let _ = child.kill();
                        let _ = child.wait();
                        break Err("agy usage timed out".to_string());
                    }
                    std::thread::sleep(Duration::from_millis(50));
                }
                Err(e) => {
                    let _ = child.kill();
                    let _ = child.wait();
                    break Err(format!("wait agy usage failed: {e}"));
                }
            }
        };

        let bytes = stdout_handle
            .and_then(|h| h.join().ok())
            .unwrap_or_default();

        match status {
            Ok(st) if st.success() => {
                let text = String::from_utf8_lossy(&bytes);
                return parse_antigravity_usage_json(&text);
            }
            Ok(st) => {
                return Err(format!("agy usage exited with status {st}"));
            }
            Err(e) => return Err(e),
        }
    }

    Err(last_err)
}

/// Parse the most recent `rate_limits` block from Codex session JSONL content.
pub fn parse_codex_rate_limits_from_jsonl(content: &str, now_secs: i64) -> Option<AgentQuota> {
    for line in content.lines().rev() {
        if !line.contains("\"rate_limits\"") {
            continue;
        }
        let Ok(val) = serde_json::from_str::<Value>(line) else {
            continue;
        };
        let rl = val
            .pointer("/payload/rate_limits")
            .or_else(|| val.get("rate_limits"));
        let Some(rl_obj) = rl.and_then(Value::as_object) else {
            continue;
        };

        let mut out = AgentQuota::default();
        for key in ["primary", "secondary"] {
            let Some(slot) = rl_obj.get(key).and_then(Value::as_object) else {
                continue;
            };
            let Some(used_pct) = slot.get("used_percent").and_then(Value::as_f64) else {
                continue;
            };
            let window_mins = slot.get("window_minutes").and_then(Value::as_u64);
            let resets_at = slot.get("resets_at").and_then(Value::as_i64);

            // If the recorded window reset time has already passed, the bucket has refreshed to 100%.
            let bucket = match resets_at {
                Some(ts) if ts > 0 && ts <= now_secs => QuotaBucket {
                    remaining_pct: 100.0,
                    reset_unix_secs: None,
                },
                Some(ts) if ts > 0 => QuotaBucket {
                    remaining_pct: (100.0 - used_pct).clamp(0.0, 100.0) as f32,
                    reset_unix_secs: Some(ts),
                },
                _ => QuotaBucket {
                    remaining_pct: (100.0 - used_pct).clamp(0.0, 100.0) as f32,
                    reset_unix_secs: None,
                },
            };

            match window_mins {
                Some(m) if (240..=360).contains(&m) => out.five_hour = Some(bucket),
                Some(m) if (9_000..=11_000).contains(&m) => out.weekly = Some(bucket),
                _ => {}
            }
        }

        if out.five_hour.is_some() || out.weekly.is_some() {
            return Some(out);
        }
    }
    None
}

fn codex_sessions_dir() -> Option<PathBuf> {
    if let Ok(codex_home) = std::env::var("CODEX_HOME") {
        let p = PathBuf::from(codex_home).join("sessions");
        if p.is_dir() {
            return Some(p);
        }
    }
    let home = std::env::var("USERPROFILE").ok()?;
    let p = PathBuf::from(home).join(".codex").join("sessions");
    if p.is_dir() {
        Some(p)
    } else {
        None
    }
}

fn list_subdirs_desc(dir: &Path) -> Vec<PathBuf> {
    let Ok(rd) = fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut dirs: Vec<(String, PathBuf)> = rd
        .flatten()
        .filter_map(|e| {
            let p = e.path();
            if p.is_dir() {
                let name = e.file_name().to_string_lossy().to_string();
                Some((name, p))
            } else {
                None
            }
        })
        .collect();
    dirs.sort_by(|a, b| b.0.cmp(&a.0));
    dirs.into_iter().map(|(_, p)| p).collect()
}

fn collect_recent_codex_jsonl_files(sessions_root: &Path) -> Vec<PathBuf> {
    let mut files: Vec<(SystemTime, PathBuf)> = Vec::new();
    let mut scanned_days = 0usize;

    'outer: for year_dir in list_subdirs_desc(sessions_root) {
        for month_dir in list_subdirs_desc(&year_dir) {
            for day_dir in list_subdirs_desc(&month_dir) {
                let mut found_in_day = false;
                if let Ok(rd) = fs::read_dir(&day_dir) {
                    for entry in rd.flatten() {
                        let p = entry.path();
                        if p.extension().and_then(|e| e.to_str()) == Some("jsonl") {
                            let mtime = entry
                                .metadata()
                                .and_then(|m| m.modified())
                                .unwrap_or(UNIX_EPOCH);
                            files.push((mtime, p));
                            found_in_day = true;
                        }
                    }
                }
                if found_in_day {
                    scanned_days += 1;
                    if scanned_days >= CODEX_MAX_SCAN_DAYS {
                        break 'outer;
                    }
                }
            }
        }
    }

    files.sort_by(|a, b| b.0.cmp(&a.0));
    files
        .into_iter()
        .take(CODEX_MAX_SCAN_FILES)
        .map(|(_, p)| p)
        .collect()
}

fn read_file_tail_string(path: &Path, max_bytes: u64) -> Option<String> {
    let mut f = File::open(path).ok()?;
    let len = f.metadata().ok()?.len();
    if len > max_bytes {
        f.seek(SeekFrom::Start(len - max_bytes)).ok()?;
    }
    let mut buf = Vec::with_capacity(len.min(max_bytes) as usize);
    f.read_to_end(&mut buf).ok()?;
    Some(String::from_utf8_lossy(&buf).into_owned())
}

pub fn fetch_codex_quota(now_secs: i64) -> Option<AgentQuota> {
    let sessions_root = codex_sessions_dir()?;
    let candidates = collect_recent_codex_jsonl_files(&sessions_root);
    for path in candidates {
        let Some(tail) = read_file_tail_string(&path, CODEX_TAIL_READ_BYTES) else {
            continue;
        };
        if let Some(q) = parse_codex_rate_limits_from_jsonl(&tail, now_secs) {
            return Some(q);
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_parse_rfc3339_utc_secs() {
        assert_eq!(parse_rfc3339_utc_secs("1970-01-01T00:00:00Z"), None);
        assert_eq!(
            parse_rfc3339_utc_secs("2026-12-08T07:55:20Z"),
            Some(1_796_716_520)
        );
        assert_eq!(parse_rfc3339_utc_secs("invalid"), None);
    }

    #[test]
    fn test_parse_antigravity_usage_json_selects_gemini_group() {
        let sample = r#"{
            "status":"SUCCESS",
            "command":{
                "name":"usage",
                "data":{
                    "groups":[
                        {
                            "name":"Gemini Models",
                            "buckets":[
                                {"id":"gemini-weekly","window":"weekly","remaining_fraction":0.44389,"reset_time":"2026-12-13T01:25:19Z"},
                                {"id":"gemini-5h","window":"5h","remaining_fraction":0.24146,"reset_time":"2026-12-08T07:55:20Z"}
                            ]
                        },
                        {
                            "name":"Claude and GPT models",
                            "buckets":[
                                {"id":"3p-weekly","window":"weekly","remaining_fraction":1.0,"reset_time":"1970-01-01T00:00:00Z"},
                                {"id":"3p-5h","window":"5h","remaining_fraction":1.0,"reset_time":"1970-01-01T00:00:00Z"}
                            ]
                        }
                    ]
                }
            }
        }"#;

        let q = parse_antigravity_usage_json(sample).expect("parse agy json");
        let b5 = q.five_hour.expect("5h bucket");
        let bw = q.weekly.expect("weekly bucket");
        assert!((b5.remaining_pct - 24.146).abs() < 0.01);
        assert!((bw.remaining_pct - 44.389).abs() < 0.01);
        assert!(b5.reset_unix_secs.is_some());
        assert!(bw.reset_unix_secs.is_some());
        assert!(!q.stale);
    }

    #[test]
    fn test_parse_codex_rate_limits_from_jsonl_converts_to_remaining() {
        let lines = concat!(
            r#"{"type":"event_msg","payload":{"type":"token_count","rate_limits":{"primary":{"used_percent":43.0,"window_minutes":10080,"resets_at":2000000000},"secondary":{"used_percent":18.5,"window_minutes":300,"resets_at":2000000000}}}}"#,
            "\n",
            r#"{"type":"other","payload":{}}"#,
            "\n"
        );
        let q = parse_codex_rate_limits_from_jsonl(lines, 1_900_000_000).expect("parse codex");
        let b5 = q.five_hour.expect("5h");
        let bw = q.weekly.expect("weekly");
        assert!((b5.remaining_pct - 81.5).abs() < 0.01);
        assert!((bw.remaining_pct - 57.0).abs() < 0.01);
    }

    #[test]
    fn test_parse_codex_rate_limits_expired_window_resets_to_100() {
        let lines = r#"{"type":"event_msg","payload":{"type":"token_count","rate_limits":{"primary":{"used_percent":75.0,"window_minutes":10080,"resets_at":1700000000},"secondary":null}}}"#;
        let q = parse_codex_rate_limits_from_jsonl(lines, 1_800_000_000).expect("parse codex");
        assert!(q.five_hour.is_none());
        let bw = q.weekly.expect("weekly");
        assert!((bw.remaining_pct - 100.0).abs() < 0.01);
        assert!(bw.reset_unix_secs.is_none());
    }
}
