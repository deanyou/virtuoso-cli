# Opt-in CIW submission

Add `--batch-ciw` to a live GUI runner command with a confirmed CIW window.
The host running VCLI must include the new operation and have xdotool and a
window manager supporting active-window queries. Use a dedicated display.
The default and `--no-direct` behavior are unchanged.

```sh
python3 scripts/gui_runner.py run scenario.json --executor live --session "$SESSION" \
  --window-id "$CIW" --output "$OUT" --batch-ciw
```

This path accepts single-line printable ASCII, a positive window PID,
`clear_first: true` and the default 10 ms key delay. Each CIW_INPUT uses one
`window action-x11 --operation ciw-submit --direct` command. The display,
window and PID come from precheck. The operation checks client geometry,
PID and active window before input. It cannot prove focus within a widget.
Two 300 ms settling delays and the 1.5 s pre-verification delay remain.
Typing completes synchronously, so there is no extra length-based sleep.

A submission receipt only confirms xdotool success. Verify a distinct
postcondition such as a fresh variable value with ciw_eval. Do not use
sensitive text on command lines. On timeout or a lost receipt, inspect the
CIW and design state manually. Never automatically resubmit the expression.

Before activating the window, the helper requires more than 600 ms for
settling plus 10 ms per ASCII character and 100 ms for final checks.
It rechecks the remaining budget before each input action using Linux
/proc/uptime, or Perl Time::HiRes CLOCK_MONOTONIC on other hosts. If the
clock is unavailable the operation fails before activation. The outer
transport timeout also includes startup overhead. A missing or invalid
receipt sets result_uncertain and requests manual recovery.
