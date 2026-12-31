// 按天滚动文件日志：qing-proxy-YYYY-MM-DD.log，保留最近 N 天（默认 3）
use chrono::{Duration, Local, NaiveDate};
use std::fs::{self, File, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};

struct State {
    dir: PathBuf,
    retain_days: u32,
    date: String,
    file: Option<File>,
}

static LOGGER: OnceLock<Mutex<State>> = OnceLock::new();
const PREFIX: &str = "qing-proxy";

pub fn init(dir: &Path, retain_days: u32) {
    let dir = dir.to_path_buf();
    if let Err(e) = fs::create_dir_all(&dir) {
        eprintln!("[qing-proxy] 创建日志目录失败 {}: {}", dir.display(), e);
    }
    let retain_days = retain_days.max(1);
    let today = Local::now().format("%Y-%m-%d").to_string();
    let file = open_log_file(&dir, &today);
    let state = State {
        dir: dir.clone(),
        retain_days,
        date: today.clone(),
        file,
    };
    let _ = LOGGER.set(Mutex::new(state));
    cleanup(&dir, &today, retain_days);
}

pub fn file_name_for(date: &str) -> String {
    format!("{}-{}.log", PREFIX, date)
}

fn open_log_file(dir: &Path, date: &str) -> Option<File> {
    OpenOptions::new()
        .create(true)
        .append(true)
        .open(dir.join(file_name_for(date)))
        .ok()
}

fn cleanup(dir: &Path, today: &str, retain_days: u32) {
    let today_date = match NaiveDate::parse_from_str(today, "%Y-%m-%d") {
        Ok(d) => d,
        Err(_) => return,
    };
    // 保留日期 [today - (retain_days - 1), today]，共 retain_days 天
    let keep_from = today_date - Duration::days(retain_days as i64 - 1);
    let entries = match fs::read_dir(dir) {
        Ok(e) => e,
        Err(_) => return,
    };
    for entry in entries.flatten() {
        let name = entry.file_name().to_string_lossy().to_string();
        let date_part = name
            .strip_prefix(&format!("{}-", PREFIX))
            .and_then(|s| s.strip_suffix(".log"));
        if let Some(date_part) = date_part {
            if let Ok(d) = NaiveDate::parse_from_str(date_part, "%Y-%m-%d") {
                if d < keep_from {
                    let _ = fs::remove_file(entry.path());
                }
            }
        }
    }
}

pub fn write(level: &str, msg: &str) {
    let now = Local::now();
    let date = now.format("%Y-%m-%d").to_string();
    let line = format!(
        "{} {:<5} [{}] {}\n",
        now.format("%Y-%m-%d %H:%M:%S%.3f"),
        level,
        PREFIX,
        msg
    );
    if let Some(lock) = LOGGER.get() {
        if let Ok(mut state) = lock.lock() {
            if state.date != date {
                state.date = date.clone();
                state.file = open_log_file(&state.dir, &date);
                cleanup(&state.dir, &date, state.retain_days);
            } else if state.file.is_none() {
                state.file = open_log_file(&state.dir, &date);
            }
            if let Some(file) = state.file.as_mut() {
                let _ = file.write_all(line.as_bytes());
                let _ = file.flush();
            }
        }
    }
    let _ = std::io::stderr().write_all(line.as_bytes());
}

pub fn info(msg: impl AsRef<str>) {
    write("INFO", msg.as_ref());
}

pub fn warn(msg: impl AsRef<str>) {
    write("WARN", msg.as_ref());
}

pub fn error(msg: impl AsRef<str>) {
    write("ERROR", msg.as_ref());
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keep_three_days_of_logs() {
        let dir = std::env::temp_dir().join(format!("qp-log-test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        for d in ["2026-12-25", "2026-12-28", "2026-12-29", "2026-12-30", "2026-12-31"] {
            fs::write(dir.join(file_name_for(d)), "x").unwrap();
        }
        cleanup(&dir, "2026-12-31", 3);
        let mut names: Vec<String> = fs::read_dir(&dir)
            .unwrap()
            .flatten()
            .map(|e| e.file_name().to_string_lossy().to_string())
            .collect();
        names.sort();
        assert_eq!(
            names,
            vec![
                "qing-proxy-2026-12-29.log".to_string(),
                "qing-proxy-2026-12-30.log".to_string(),
                "qing-proxy-2026-12-31.log".to_string(),
            ]
        );
        let _ = fs::remove_dir_all(&dir);
    }
}
