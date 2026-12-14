use super::*;
use sha2::{Digest, Sha256};
use std::io::{Read, Write};

fn command(digest: &str, name: &str, file: Option<&str>) -> String {
    let mut args = vec![
        "sh",
        "-c",
        include_str!("cache.sh"),
        "vcli-cache",
        digest,
        name,
    ];
    args.extend(file);
    args.into_iter()
        .map(shell_quote)
        .collect::<Vec<_>>()
        .join(" ")
}

fn run(transport: &dyn RemoteTransport, cmd: String) -> Result<String> {
    let reply = transport.run_command(&CommandRequest::untimed(cmd))?;
    if !reply.success || reply.exit_status != 0 {
        return Err(VirtuosoError::Ssh(format!(
            "SKILL cache operation failed (exit {})",
            reply.exit_status
        )));
    }
    Ok(reply.stdout.trim_end_matches(['\r', '\n']).to_owned())
}

pub(super) fn stage(transport: &dyn RemoteTransport, local: &Path, name: &str) -> Result<String> {
    if name.chars().any(char::is_control) || name.contains('/') || matches!(name, "." | ".." | "") {
        return Err(VirtuosoError::Config(
            "invalid cached SKILL filename".into(),
        ));
    }
    if !local.metadata()?.is_file() {
        return Err(VirtuosoError::Config("not a regular file".into()));
    }
    let dir = tempfile::tempdir()?;
    let source = dir.path().join(name);
    let mut input = std::fs::File::open(local)?;
    let mut snapshot = std::fs::File::create(&source)?;
    let mut hash = Sha256::new();
    let mut buf = [0; 16384];
    loop {
        let n = input.read(&mut buf)?;
        if n == 0 {
            break;
        }
        snapshot.write_all(&buf[..n])?;
        hash.update(&buf[..n]);
    }
    drop(snapshot);
    let digest = hex::encode(hash.finalize());
    let response = run(transport, command(&digest, name, None))?;
    let (state, directory) = response
        .split_once(' ')
        .filter(|(s, d)| {
            matches!(*s, "hit" | "miss")
                && d.starts_with('/')
                && !d.chars().any(char::is_control)
                && d.rsplit('/')
                    .next()
                    .is_some_and(|part| part.starts_with("vcli-skill-"))
        })
        .ok_or_else(|| VirtuosoError::Ssh("invalid SKILL cache receipt".into()))?;
    let file = format!("{directory}/{name}");
    if state == "miss" {
        let publish = || -> Result<()> {
            transport.upload_file(&UploadFileRequest::untimed(&source, &file))?;
            if run(transport, command(&digest, name, Some(&file)))? != "published" {
                return Err(VirtuosoError::Ssh(
                    "unconfirmed SKILL cache publication".into(),
                ));
            }
            Ok(())
        };
        if let Err(err) = publish() {
            // Only remove this attempt's file and empty staging directory.
            // A disconnected transport may also fail cleanup. Keep the first error.
            let cleanup = format!(
                "rm -f -- {} && rmdir -- {}",
                shell_quote(&file),
                shell_quote(directory)
            );
            let _ = run(transport, cleanup);
            return Err(err);
        }
    }
    Ok(file)
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use super::*;
    use crate::transport::contract::{
        CommandResult, Deadline, DownloadDirRequest, DownloadFileRequest, TransportError,
        UploadTextRequest,
    };
    use std::{
        fs,
        process::Command,
        sync::atomic::{AtomicUsize, Ordering},
    };

    struct Host {
        home: tempfile::TempDir,
        uploads: AtomicUsize,
        corrupt: bool,
        interrupt: bool,
    }
    impl Host {
        fn new() -> Self {
            Self {
                home: tempfile::Builder::new()
                    .prefix("cache test '")
                    .tempdir()
                    .unwrap(),
                uploads: AtomicUsize::new(0),
                corrupt: false,
                interrupt: false,
            }
        }
    }
    type T<Ty> = std::result::Result<Ty, TransportError>;
    impl RemoteTransport for Host {
        fn run_command(&self, req: &CommandRequest) -> T<CommandResult> {
            let out = Command::new("sh")
                .args(["-c", &req.command])
                .env("HOME", self.home.path())
                .env("TMPDIR", self.home.path())
                .output()
                .unwrap();
            Ok(CommandResult {
                success: out.status.success(),
                exit_status: out.status.code().unwrap_or(-1),
                stdout: String::from_utf8(out.stdout).unwrap(),
                stderr: String::from_utf8(out.stderr).unwrap(),
                duration: std::time::Duration::ZERO,
            })
        }
        fn upload_file(&self, req: &UploadFileRequest) -> T<()> {
            self.uploads.fetch_add(1, Ordering::SeqCst);
            if self.interrupt {
                fs::write(&req.remote, b"partial").unwrap();
                return Err(TransportError::LocalIo("upload interrupted".into()));
            }
            if self.corrupt {
                fs::write(&req.remote, b"truncated").unwrap()
            } else {
                fs::copy(&req.local, &req.remote).unwrap();
            }
            Ok(())
        }
        fn test_connection(&self, _: Deadline) -> T<bool> {
            unreachable!()
        }
        fn download_file(&self, _: &DownloadFileRequest) -> T<()> {
            unreachable!()
        }
        fn download_dir(&self, _: &DownloadDirRequest) -> T<()> {
            unreachable!()
        }
        fn upload_text(&self, _: &UploadTextRequest) -> T<()> {
            unreachable!()
        }
    }

    #[test]
    fn reuse_verified_bytes_but_keep_private_paths_and_language() {
        let host = Host::new();
        let source = host.home.path().join("a.il");
        fs::write(&source, b"1+2").unwrap();
        let first = stage(&host, &source, "a.il").unwrap();
        fs::write(&first, b"modified").unwrap();
        let second = stage(&host, &source, "name with ' quote.ils").unwrap();
        assert_ne!(Path::new(&first).parent(), Path::new(&second).parent());
        assert!(second.ends_with("/name with ' quote.ils"));
        assert_eq!(fs::read(second).unwrap(), b"1+2");
        assert_eq!(host.uploads.load(Ordering::SeqCst), 1);
        let blob = host
            .home
            .path()
            .join(".vcli-skill-cache-v1")
            .join(hex::encode(Sha256::digest(b"1+2")));
        fs::write(blob, b"bad").unwrap();
        assert_eq!(
            fs::read(stage(&host, &source, "a.il").unwrap()).unwrap(),
            b"1+2"
        );
        fs::write(&source, b"2+2").unwrap();
        assert_eq!(
            fs::read(stage(&host, &source, "a.il").unwrap()).unwrap(),
            b"2+2"
        );
        assert_eq!(host.uploads.load(Ordering::SeqCst), 3);
    }

    #[test]
    fn reject_corrupt_upload_and_symlink_cache() {
        let mut host = Host::new();
        let source = host.home.path().join("probe.il");
        fs::write(&source, b"1+2").unwrap();
        let cache = host.home.path().join(".vcli-skill-cache-v1");
        std::os::unix::fs::symlink(host.home.path(), &cache).unwrap();
        assert!(stage(&host, &source, "probe.il").is_err());
        assert_eq!(host.uploads.load(Ordering::SeqCst), 0);
        fs::remove_file(&cache).unwrap();
        host.corrupt = true;
        assert!(stage(&host, &source, "probe.il").is_err());
        host.interrupt = true;
        let err = stage(&host, &source, "name with ' quote.il").unwrap_err();
        assert!(err.to_string().contains("upload interrupted"));
        assert_eq!(fs::read_dir(cache).unwrap().count(), 0);
        assert_eq!(fs::read_dir(host.home.path()).unwrap().count(), 2);
    }

    #[test]
    fn concurrent_misses_publish_complete_files() {
        let host = Host::new();
        let source = host.home.path().join("probe.il");
        fs::write(&source, b"t").unwrap();
        std::thread::scope(|scope| {
            for _ in 0..6 {
                scope.spawn(|| {
                    assert_eq!(
                        fs::read(stage(&host, &source, "probe.il").unwrap()).unwrap(),
                        b"t"
                    )
                });
            }
        });
        let before = host.uploads.load(Ordering::SeqCst);
        assert_eq!(
            fs::read(stage(&host, &source, "probe.il").unwrap()).unwrap(),
            b"t"
        );
        assert_eq!(host.uploads.load(Ordering::SeqCst), before);
    }
}
