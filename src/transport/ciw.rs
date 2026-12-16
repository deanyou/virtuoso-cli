use super::{
    contract::{CommandRequest, RemoteTransport},
    ssh::shell_quote,
};
use crate::error::{Result, VirtuosoError};
use std::time::Duration;

fn window_number(id: &str) -> Result<u32> {
    let parsed = match id.strip_prefix("0x").or_else(|| id.strip_prefix("0X")) {
        Some(hex) => u32::from_str_radix(hex, 16),
        None => id.parse(),
    };
    parsed
        .ok()
        .filter(|v| *v != 0)
        .ok_or_else(|| VirtuosoError::Config("invalid CIW window id".into()))
}

pub(crate) fn submit(
    transport: &dyn RemoteTransport,
    id: &str,
    pid: Option<u32>,
    display: &str,
    text: Option<&str>,
    timeout: u64,
) -> Result<serde_json::Value> {
    let wid = window_number(id)?;
    let pid = pid
        .filter(|v| *v > 0)
        .ok_or_else(|| VirtuosoError::Config("ciw-submit requires a positive PID".into()))?;
    let text = text
        .filter(|s| !s.trim().is_empty() && s.bytes().all(|b| matches!(b, 32..=126)))
        .ok_or_else(|| {
            VirtuosoError::Config("ciw-submit requires printable single-line ASCII".into())
        })?;
    if display.is_empty() || display.chars().any(char::is_control) || !(1..=300).contains(&timeout)
    {
        return Err(VirtuosoError::Config(
            "invalid CIW display or timeout".into(),
        ));
    }
    let command = format!(
        "env DISPLAY={} sh -c {} ciw {wid} {pid} {} {timeout}",
        shell_quote(display),
        shell_quote(include_str!("ciw.sh")),
        shell_quote(text)
    );
    let reply = transport
        .run_command(&CommandRequest::with_exec_timeout(
            command,
            Duration::from_secs(timeout),
        ))
        .map_err(|_| {
            VirtuosoError::Execution(
                "CIW transport failed, submission unknown. Do not replay.".into(),
            )
        })?;
    if !reply.success || reply.exit_status != 0 || reply.stdout.trim() != "vcli-ciw-submitted" {
        return Err(VirtuosoError::Execution(
            "CIW submission unconfirmed. Check the window before retrying.".into(),
        ));
    }
    Ok(
        serde_json::json!({"status":"success","operation":"ciw-submit","window_id":id,"pid":pid,"submitted":true}),
    )
}
