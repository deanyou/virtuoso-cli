use super::{
    parser::{self, parse_fnd_content, SkillEntry},
    SearchMode,
};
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
) -> Option<(Vec<SkillEntry>, usize)> {
    let bytes = fs::read(path).ok()?;
    let (checksum, body) = bytes.split_at_checked(32)?;
    let (manifest, rows) = body.split_at_checked(32)?;
    if manifest != stamp || rows.len() % 12 != 0 || &Sha256::digest(body)[..] != checksum {
        return None;
    }
    let key = Sha256::digest(query.as_bytes());
    let mut entries = Vec::new();
    let mut last = None;
    for row in rows.as_chunks::<12>().0 {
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
    Some((entries, rows.len() / 12))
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

pub(super) fn lookup(dir: &Path, query: &str, root: &Path) -> io::Result<(Vec<SkillEntry>, usize)> {
    let dir = dir.canonicalize()?;
    let path = root.join(hex::encode(Sha256::digest(
        dir.as_os_str().as_encoded_bytes(),
    )));
    let (files, stamp) = snapshot(&dir)?;
    if let Some(entries) = candidates(&path, &stamp, query, &files) {
        if snapshot(&dir)?.1 != stamp {
            return Err(io::Error::other("full Finder scan required"));
        }
        return Ok(entries);
    }
    let mut body = stamp.to_vec();
    let mut entries = Vec::new();
    for (id, file) in files.iter().enumerate() {
        let id = u32::try_from(id).map_err(io::Error::other)?;
        let content = fs::read_to_string(file)?;
        let name = file
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or("unknown");
        parser::visit_fields(&content, |fields| {
            body.extend_from_slice(&Sha256::digest(fields[0].as_bytes())[..8]);
            body.extend_from_slice(&id.to_le_bytes());
            if fields[0] == query {
                entries.push(parser::owned(fields, name));
            }
        });
    }
    if snapshot(&dir)?.1 != stamp {
        return Err(io::Error::other("Finder changed during indexing"));
    }
    let _ = save(&path, &body);
    Ok((entries, (body.len() - 32) / 12))
}

pub(super) fn search(
    dir: &Path,
    query: &str,
    mode: SearchMode,
    limit: usize,
    desc: bool,
    scan: impl Fn(&[PathBuf]) -> io::Result<Vec<SkillEntry>>,
) -> io::Result<Vec<SkillEntry>> {
    let (files, stamp) = snapshot(dir)?;
    let key = Sha256::new()
        .chain_update(stamp)
        .chain_update(format!("{mode}:{limit}:{desc}:{query}"))
        .finalize();
    let path =
        crate::runtime_paths::cache_subdir(&["finder-search-v1"]).join(format!("{:02x}", key[0]));
    if let Ok(bytes) = fs::read(&path) {
        if let Some(selected) = decode(&bytes, &key, &files, limit) {
            let entries = scan(&selected)?;
            if snapshot(dir)?.1 == stamp {
                return Ok(entries);
            }
            return Err(io::Error::other("Finder changed during search"));
        }
    }
    let entries = scan(&files)?;
    if snapshot(dir)?.1 != stamp {
        return Err(io::Error::other("Finder changed during search"));
    }
    let names: std::collections::HashSet<_> = entries
        .iter()
        .filter_map(|e| e.source_file.as_deref())
        .collect();
    let mut body = key.to_vec();
    for (id, file) in files.iter().enumerate() {
        let Some(name) = file.file_name().and_then(|s| s.to_str()) else {
            return Ok(entries);
        };
        if names.contains(name) {
            body.extend_from_slice(&u32::try_from(id).map_err(io::Error::other)?.to_le_bytes());
        }
    }
    let _ = save(&path, &body);
    Ok(entries)
}

fn decode(bytes: &[u8], key: &[u8], files: &[PathBuf], limit: usize) -> Option<Vec<PathBuf>> {
    let (checksum, body) = bytes.split_at_checked(32)?;
    let rows = body.strip_prefix(key)?;
    if rows.len() % 4 != 0 || rows.len() / 4 > limit || &Sha256::digest(body)[..] != checksum {
        return None;
    }
    rows.as_chunks::<4>()
        .0
        .iter()
        .map(|row| {
            let id = u32::from_le_bytes(*row) as usize;
            files.get(id).cloned()
        })
        .collect()
}
