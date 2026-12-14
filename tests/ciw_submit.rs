#![cfg(unix)]
use std::{fs, os::unix::fs::PermissionsExt, process::Command};

#[test]
fn submit_checks_identity_and_never_continues_after_failure() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    let tool = root.join("xdotool");
    fs::write(
        &tool,
        r#"#!/bin/sh
echo "$*" >> "$HOME/events"
[ "$1" != "$FAIL" ] || exit 9
case "$1" in
 getwindowpid) echo 123;;
 getactivewindow) if [ "$FAIL" = focus ] && [ -e "$HOME/typed" ]; then echo 43; else echo 42; fi;;
 getwindowgeometry) printf 'WIDTH=640\nHEIGHT=480\n';;
 type) touch "$HOME/typed"; if [ "$FAIL" = slow ]; then sleep 2; fi;;
esac
"#,
    )
    .unwrap();
    fs::set_permissions(tool, fs::Permissions::from_mode(0o700)).unwrap();
    let expression = "printf(\"don't $(echo expand)\")";
    for fail in [
        "budget",
        "windowactivate",
        "getwindowgeometry",
        "click",
        "key",
        "type",
        "focus",
        "slow",
        "pid",
        "",
    ] {
        fs::write(root.join("events"), "").unwrap();
        let _ = fs::remove_file(root.join("typed"));
        let out = Command::new(env!("CARGO_BIN_EXE_vcli"))
            .env_clear()
            .env("HOME", root)
            .env("PATH", format!("{}:/usr/bin:/bin", root.display()))
            .env("FAIL", fail)
            .args([
                "window",
                "action-x11",
                "--direct",
                "--operation",
                "ciw-submit",
                "--pid",
                if fail == "pid" { "124" } else { "123" },
                "--window-id",
                "0x2a",
                "--timeout",
                match fail {
                    "budget" => "1",
                    "slow" => "2",
                    _ => "15",
                },
                "--display",
                ":0",
                "--text",
                if fail == "budget" {
                    "123456789012345678901234567890"
                } else {
                    expression
                },
                "--format",
                "json",
            ])
            .output()
            .unwrap();
        if fail == "slow" {
            std::thread::sleep(std::time::Duration::from_millis(1200));
        }
        let log = fs::read_to_string(root.join("events")).unwrap();
        if fail == "budget" {
            // 600 ms settling + 300 ms typing + 100 ms reserve leaves no margin.
            assert!(!out.status.success());
            assert!(log.is_empty(), "{log}");
            continue;
        }
        assert!(!log.is_empty(), "{fail}: {out:?}");
        assert_eq!(
            out.status.success(),
            fail.is_empty(),
            "{fail}: {out:?} {log}"
        );
        assert_eq!(
            log.matches("key --window 42 Return").count(),
            usize::from(fail.is_empty()),
            "{log}"
        );
        assert!(!String::from_utf8_lossy(&out.stderr).contains("expand"));
        if fail.is_empty() {
            assert!(log.contains("mousemove --window 42 320 460"));
            assert!(log.contains(expression));
            let json: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
            assert_eq!(json["submitted"], true);
        }
    }
}
