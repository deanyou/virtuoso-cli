use chrono::Utc;
use serde::{Deserialize, Serialize};
use std::io::{BufRead, BufReader, Write};
use std::path::PathBuf;
use std::sync::{Mutex, OnceLock};

static CMD_LOCK: OnceLock<Mutex<()>> = OnceLock::new();

fn cmd_lock() -> std::sync::MutexGuard<'static, ()> {
    CMD_LOCK
        .get_or_init(|| Mutex::new(()))
        .lock()
        .expect("cmd history lock poisoned")
}

#[derive(Debug, Serialize, Deserialize, Clone)]
pub struct SkillEntry {
    pub ts: String,
    pub skill: String,
    pub ok: bool,
    pub output: String,
}

#[derive(Debug, Serialize, Deserialize, Clone)]
pub struct CmdEntry {
    pub ts: String,
    pub session: Option<String>,
    pub cmd: Vec<String>,
    pub exit_code: i32,
}

pub fn history_dir() -> PathBuf {
    crate::runtime_paths::cache_subdir(&["history"])
}

fn write_jsonl_line(path: &std::path::Path, line: &str) {
    if let Ok(mut f) = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
    {
        let _ = writeln!(f, "{line}");
    }
}

pub fn append_skill(session_id: &str, skill: &str, ok: bool, output: &str) {
    let dir = history_dir();
    let _ = std::fs::create_dir_all(&dir);
    let entry = SkillEntry {
        ts: Utc::now().to_rfc3339(),
        skill: skill.to_string(),
        ok,
        output: output.chars().take(512).collect(),
    };
    if let Ok(line) = serde_json::to_string(&entry) {
        write_jsonl_line(&dir.join(format!("{session_id}.jsonl")), &line);
    }
}

pub fn append_cmd(args: &[String], session: Option<&str>, exit_code: i32) {
    let _guard = cmd_lock();
    let dir = history_dir();
    let _ = std::fs::create_dir_all(&dir);
    let entry = CmdEntry {
        ts: Utc::now().to_rfc3339(),
        session: session.map(String::from),
        cmd: args.to_vec(),
        exit_code,
    };
    if let Ok(line) = serde_json::to_string(&entry) {
        write_jsonl_line(&dir.join("cmd.jsonl"), &line);
    }
}

fn recent<T>(path: PathBuf, limit: usize, mut select: impl FnMut(&str) -> Option<T>) -> Vec<T> {
    let Ok(file) = std::fs::File::open(path) else {
        return Vec::new();
    };
    if limit != 0 {
        return crate::streaming::tail::matching(file, limit, select).unwrap_or_default();
    }

    let mut reader = BufReader::new(file);
    let mut line = String::new();
    let mut result = Vec::new();
    loop {
        line.clear();
        match reader.read_line(&mut line) {
            Ok(0) => return result,
            Ok(_) => result.extend(select(line.lines().next().unwrap_or_default())),
            Err(_) => return Vec::new(),
        }
    }
}

pub fn load_skill(session_id: &str, limit: usize) -> Vec<SkillEntry> {
    let path = history_dir().join(format!("{session_id}.jsonl"));
    recent(path, limit, |line| serde_json::from_str(line).ok())
}

pub fn load_cmd(session_filter: Option<&str>, limit: usize) -> Vec<CmdEntry> {
    let _guard = cmd_lock();
    let path = history_dir().join("cmd.jsonl");
    recent(path, limit, |line| {
        let entry: CmdEntry = serde_json::from_str(line).ok()?;
        session_filter
            .is_none_or(|id| entry.session.as_deref() == Some(id))
            .then_some(entry)
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unlimited_history_streams_in_order_and_limit_counts_only_matches() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("history.jsonl");
        std::fs::write(&path, "1\r\ninvalid\n2\n3\ninvalid").unwrap();
        let number = |line: &str| line.parse::<u32>().ok();
        assert_eq!(recent(path.clone(), 0, number), [1, 2, 3]);
        assert_eq!(recent(path, 2, number), [2, 3]);
    }
}
