use chrono::Utc;
use serde::{Deserialize, Serialize};
use std::io::Write;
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

fn recent<T>(path: PathBuf, limit: usize, select: impl FnMut(&str) -> Option<T>) -> Vec<T> {
    // History uses zero for unlimited, unlike Maestro --tail 0.
    let count = if limit == 0 { usize::MAX } else { limit };
    std::fs::File::open(path)
        .and_then(|file| crate::streaming::tail::matching(file, count, select))
        .unwrap_or_default()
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
