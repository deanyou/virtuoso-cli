use super::parser::{parse_fnd_content, SkillEntry};
use sha2::{Digest, Sha256};
use std::{
    fs,
    io::{self, Write},
    os::unix::fs::MetadataExt,
    path::{Path, PathBuf},
};

fn snapshot(dir: &Path) -> io::Result<(Vec<PathBuf>, [u8; 32])> {
    let mut files = Vec::new();
    let mut hash = Sha256::new();
    for entry in fs::read_dir(dir)? {
        let path = entry?.path();
        if path.extension().is_none_or(|ext| ext != "fnd") {
            continue;
        }
        let meta = fs::metadata(&path)?;
        if !meta.is_file() {
            return Err(io::Error::other("non-file Finder entry"));
        }
        hash.update(path.as_os_str().as_encoded_bytes());
        hash.update([0]);
        for val in [
            meta.dev(),
            meta.ino(),
            meta.len(),
            meta.mtime() as u64,
            meta.mtime_nsec() as u64,
            meta.ctime() as u64,
            meta.ctime_nsec() as u64,
        ] {
            hash.update(val.to_le_bytes());
        }
        files.push(path);
    }
    Ok((files, hash.finalize().into()))
}

fn parse(path: &Path) -> io::Result<Vec<SkillEntry>> {
    let content = fs::read_to_string(path)?;
    let name = path
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("unknown");
    Ok(parse_fnd_content(&content, name))
}

fn candidates(
    path: &Path,
    stamp: &[u8; 32],
    query: &str,
    files: &[PathBuf],
) -> Option<Vec<SkillEntry>> {
    let bytes = fs::read(path).ok()?;
    let (checksum, body) = bytes.split_at_checked(32)?;
    let (manifest, rows) = body.split_at_checked(32)?;
    if manifest != stamp || rows.len() % 12 != 0 || &Sha256::digest(body)[..] != checksum {
        return None;
    }
    let key = Sha256::digest(query.as_bytes());
    let mut entries = Vec::new();
    let mut last = None;
    for row in rows.chunks_exact(12) {
        if row[..8] != key[..8] {
            continue;
        }
        let id = u32::from_le_bytes(row[8..].try_into().ok()?) as usize;
        if last == Some(id) {
            continue;
        }
        last = Some(id);
        entries.extend(
            parse(files.get(id)?)
                .ok()?
                .into_iter()
                .filter(|e| e.name == query),
        );
    }
    Some(entries)
}

fn save(path: &Path, body: &[u8]) -> io::Result<()> {
    let parent = path.parent().unwrap();
    fs::create_dir_all(parent)?;
    let mut temp = tempfile::NamedTempFile::new_in(parent)?;
    temp.write_all(&Sha256::digest(body))?;
    temp.write_all(body)?;
    temp.persist(path)?;
    Ok(())
}

pub(super) fn lookup(dir: &Path, query: &str, root: &Path) -> io::Result<Vec<SkillEntry>> {
    let dir = dir.canonicalize()?;
    let path = root.join(hex::encode(Sha256::digest(
        dir.as_os_str().as_encoded_bytes(),
    )));
    let (files, stamp) = snapshot(&dir)?;
    if let Some(entries) = candidates(&path, &stamp, query, &files) {
        if entries.is_empty() || snapshot(&dir)?.1 != stamp {
            return Err(io::Error::other("full Finder scan required"));
        }
        return Ok(entries);
    }
    let mut body = stamp.to_vec();
    let mut entries = Vec::new();
    for (id, file) in files.iter().enumerate() {
        let id = u32::try_from(id).map_err(io::Error::other)?;
        for entry in parse(file)? {
            body.extend_from_slice(&Sha256::digest(entry.name.as_bytes())[..8]);
            body.extend_from_slice(&id.to_le_bytes());
            entries.push(entry);
        }
    }
    if snapshot(&dir)?.1 != stamp {
        return Err(io::Error::other("Finder changed during indexing"));
    }
    let _ = save(&path, &body);
    Ok(entries)
}
