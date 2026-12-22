# virtuoso-cli — Agent Guide

CLI tool for controlling Cadence Virtuoso from the command line. Three binaries:
`vcli` (main CLI), `vtui` (TUI), `virtuoso-daemon` (background bridge relay, requires `--features daemon`).

## Build & Test

```bash
cargo build                          # debug build
cargo build --release
cargo build --features daemon        # required to build virtuoso-daemon
cargo test                           # 1678 unit + 223 integration tests, no live Virtuoso needed
cargo clippy -- -D warnings
cargo fmt --check
```

All CI checks must pass. Run `cargo test && cargo clippy -- -D warnings && cargo fmt --check` before finishing any task.

The test counts move with the suite; re-derive them with
`grep -rn "#\[test\]" src/ | wc -l` (unit) and
`grep -rn "#\[test\]" tests/ | wc -l` (integration).

## Source Layout

```
src/
  main.rs            # clap entry point, command dispatch
  vtui.rs            # TUI binary entry point
  lib.rs             # shared library root
  error.rs           # VirtuosoError enum + exit code mapping
  config.rs          # Config::from_env() — all env vars here
  models.rs          # SessionInfo, JobInfo, shared structs
  history.rs         # per-session SKILL log + global cmd.jsonl
  output.rs          # JSON output helpers
  commands/          # one file per subcommand (session, maestro, skill, ...)
  client/
    bridge.rs        # TCP bridge: VirtuosoClient, STX/NAK protocol, escape_skill_string()
    maestro_ops.rs   # SKILL string builders for Maestro
    window_ops.rs    # SKILL string builders for window management
    skill_sexp.rs    # S-expression parser for SKILL return values
  daemon/            # virtuoso-daemon binary (feature-gated)
  transport/         # SSH tunnel and ControlMaster management
  spectre/           # standalone Spectre netlist / PSF parsing (no bridge needed)
  ocean/             # Ocean expression evaluator
  tui/               # TUI widgets and layout
```

## Critical Invariants

### `VirtuosoResult` has two layers — always use `skill_ok()`

```rust
r.ok()        // transport layer only (STX frame received vs NAK)
r.skill_ok()  // transport + SKILL returned non-nil  ← use this for all SKILL checks
```

SKILL failures return `nil` over a successful STX frame — `ok()` returns `true` for a SKILL
failure. Always check `r.skill_ok()` and propagate `Err(VirtuosoError::Execution(...))`.

### Error propagation — `VirtuosoError`, not `anyhow`

`src/error.rs` defines all error variants and their exit codes. Do not add `anyhow` as a
dependency. Only validate at system boundaries (user input, file I/O, external commands);
trust types internally.

Variants: `Connection`, `Execution`, `Ssh`, `Io`, `Json`, `Timeout`, `Config`, `NotFound`, `Conflict`.

### Security

- All user input entering a SKILL string **must** go through `bridge::escape_skill_string()`
- External commands use `Command::new()` + separate arguments — no shell string concatenation
- Do not commit credentials, license paths, fab process data, or PDK model files

## Adding a New Command

1. Define the JSON output shape first.
2. Add `src/commands/xxx.rs` → `pub fn do_thing(...) -> Result<Value>`.
3. Register in `src/commands/mod.rs` and add a clap variant + dispatch branch in `src/main.rs`.
4. If Virtuoso access is needed: `let client = VirtuosoClient::from_env()?;` and check `skill_ok()`.
5. Put SKILL string construction in `src/client/<domain>_ops.rs`; keep the command layer focused on argument parsing and JSON assembly.

## Binary vs Script boundary

- **Binary**: operations with a fixed success/fail semantic, security boundaries, state that persists across calls (job UUIDs, session files), performance-sensitive sweeps.
- **Script** (`.claude/skills/<name>/scripts/*.py`): multi-step workflows, PDK-specific logic, design methodology — anything that changes with process technology or IP.

## Session Files

Sessions are stored as JSON in `~/.cache/virtuoso_bridge/sessions/<id>.json`.
`SessionInfo::list()` returns all files; `list_alive()` filters to ports that are currently bound.
Test helpers must bind a real `TcpListener` for sessions that should survive concurrent `cleanup()` calls.

## Three-Host Model (Local → Jump → Compute)

Most EDA setups involve three distinct machines, and the most common
remote-debugging failure is pointing `VB_REMOTE_HOST` at the wrong one.
This is the canonical layout and the one `vcli tunnel status` now
verifies (see `HostnameCheck` in `src/commands/tunnel.rs`):

```
┌──────────────┐    SSH     ┌──────────────┐    SSH     ┌──────────────────┐
│  Local box   │ ─────────▶ │  Jump host   │ ─────────▶ │  Compute host    │
│              │            │  (bastion)   │            │  (Virtuoso runs  │
│  where vcli  │            │              │            │   here)          │
│  is invoked  │            │  may NOT     │            │                  │
│              │            │  have VCL /  │            │  HBridge listens │
│              │            │  Virtuoso    │            │  on a TCP port   │
└──────────────┘            └──────────────┘            └──────────────────┘
       │                                                       ▲
       │  VB_REMOTE_HOST must point HERE (compute host) ──────┘
       │  NOT to the jump host — that's the most common bug.
       │
       └─ VB_JUMP_HOST is the host SSH uses to reach compute
          (separate from VB_REMOTE_HOST).
```

**The single rule**:

> `VB_REMOTE_HOST` = the machine **running Virtuoso** (the compute host).
> `VB_JUMP_HOST`  = the host SSH uses to **reach** that machine.
> These are *not* the same value in a jump-host setup.

**Diagnostic flow** when the daemon connects but you see "no cells" or
"library not found":

```bash
vcli tunnel status --format json | jq '.daemon.hostname_check'
# {
#   "configured": "jump-bastion-01",   ← your VB_REMOTE_HOST
#   "actual":     "compute-eda-42",    ← what getHostName() says
#   "mismatch":   true                 ← jump-host misconfig
# }
```

If `mismatch: true`, fix `VB_REMOTE_HOST` (not `VB_JUMP_HOST`):

```bash
export VB_REMOTE_HOST=compute-eda-42    # not the bastion
export VB_JUMP_HOST=jump-bastion-01
```

**`vcli tunnel status` Table output** surfaces a prominent `⚠` warning
on mismatch with both hostnames spelled out — no need to JSON-parse
during a debugging session.

## Environment Variables

All configuration via env vars — see `src/config.rs` `Config::from_env()`.
Key vars: `VB_HOST`, `VB_PORT`, `VB_SESSION`, `VB_TIMEOUT` (default 30 s; set to 120 for busy servers),
`VB_REMOTE_HOST`, `VB_JUMP_HOST`, `VB_CLIENT_ID`/`VB_PROFILE` (per-client scratch isolation),
`VB_CACHE_DIR` / `VB_HOME` / `VB_LOG_DIR` / `VB_OUTPUT_DIR` / `VB_TMP_DIR` / `VB_STATE_DIR` / `VB_CONFIG_DIR`
(overrides for `runtime_paths::cache_root` etc. — see `src/runtime_paths.rs`),
`VB_TARGETS_FILE` (explicit path to `targets.yaml`; overrides `~/.vcli/targets.yaml` — required on Windows,
where `dirs::home_dir()` reads `FOLDERID_Profile` and ignores `HOME`),
`VB_SKILLS_DIR` (skills root published as MCP resources by `vcli mcp serve`; defaults to the
nearest `.claude/skills` — a set-but-invalid value fails the server startup).

## GUI Debugging

涉及 Virtuoso 窗口操作、X11 自动化、GUI 回归测试时，使用 `.claude/skills/virtuoso-gui-debug/` 技能：

- **`--executor fake`** — 离线确定性回放，用于回归测试和逻辑验证
- **`--executor live`** — 通过 vcli CLI（本地或 SSH）驱动远程 Virtuoso 会话，服务端重新校验窗口身份
- **`--executor local`** — 直接调用 xdotool 操作本地 X11 DISPLAY，支持 `SCROLL`（vcli 暂不支持滚轮）

快速检查用 `scripts/xdotool_cli.py`（env/state/find/shot/click/type/key/drag/scroll/wait/smoke）。
场景 DSL 规范见 `references/scenario-schema.md`，xdotool 命令参考见 `references/xdotool-cheatsheet.md`。
测试：`cd .claude/skills/virtuoso-gui-debug && python3 -m unittest discover tests`。

**CI 会跑这些测试**：`.github/workflows/skill-tests.yml` 在 `.claude/skills/**`、`.agents/skills/**`、
`scripts/sync_skills.py` 或 `tests/test_sync_skills.py` 变更时触发，对 Python 3.9 / 3.13 各跑一次
（脚本见 `.github/scripts/run-skill-tests.sh`）：先过**双树漂移闸门**
（`sync_skills.py --check --strict-pending`），再对两棵树分别做语法检查与 unittest 套件。
纯 Rust 的 PR 不会触发它，因此它仍是 skill 类改动的唯一自动化验证 —— 但**不要**因为 Rust
工作流全绿就假定 skill 脚本没问题。改动 `.claude/skills/` 后必须跑一次
`python3 scripts/sync_skills.py` 把 Codex 侧镜像同步上，否则闸门会红。

## Project Engineering Workflow

Use `$pstack-vcli` for evidence-driven investigation, design, bug fixing,
refactoring, and review of this repository. The project-specific port of
`backnotprop/pstack` lives in `.claude/skills/pstack-vcli/`; Codex discovers
the same skill through `.agents/skills/pstack-vcli`.

It preserves the vcli invariants above and delegates circuit methodology to
existing EDA skills. Its reusable checker is
`python3 .claude/skills/pstack-vcli/scripts/verify.py --scope all`.
See `docs/pstack-vcli-assessment.md` for scope, provenance, and validation.

## EvoOntology — Semantic Layer

项目配备了 EvoOntology 本体层，提供 IC 设计自动化的语义知识图谱。

### 核心文件

```
.evoontology/
├── project.json          # 项目上下文（rolling_trajectory 模式）
├── active.json          # 当前激活版本
├── versions/
│   └── ontology_v2/    # 当前活跃版本
│       ├── terms.json       # 17 个术语
│       ├── mappings.json     # 16 个数据映射
│       ├── relations.json    # 13 个语义关系
│       ├── constraints.json   # 10 个业务约束
│       └── evidence.json     # 15 条可复现证据
└── trajectories/        # 30 个任务轨迹
```

### 约束覆盖

| 约束 | 触发关键词数 | 示例 |
|------|-------------|------|
| `skill_nil_means_failure` | 12 | "SKILL returns nil", "got nothing back" |
| `psf_requires_success` | 19 | "no output files", "results directory empty" |
| `session_auto_disconnect` | 18 | "session died", "Virtuoso crashed" |
| `ac_mag_requires_mag_param` | 18 | "AC shows zero", "no frequency response" |
| `remote_tunnel_prerequisite` | 12 | "connection refused remote", "VB_REMOTE_HOST" |

### 演化历史

| 版本 | 关键词数 | 改进 |
|------|----------|------|
| ontology_v0 | 40 | 初始构建 |
| ontology_v1 | 68 | +28 自然语言关键词 |
| ontology_v2 | 125 | +57 同义词扩展 |
| ontology_v3 | 125 | +5 GUI Debug 术语 + 3 约束 |

### 命令

```bash
/evo:build      # 构建初始本体层（首次）
/evo:evolve     # 基于轨迹演化优化
/evo:status     # 查看当前状态
```

### EvoOntology × GUI Debug 配合

| 领域 | 覆盖 | 术语示例 |
|------|------|----------|
| SKILL/Spectre 仿真 | ✅ | `skill_result`, `simulation_result`, `gm_over_id` |
| GUI Debug (RSI) | ✅ v3 | `gui_scenario`, `gui_executor`, `gui_verifier_result` |

**GUI Debug 能力矩阵** (详见 `.claude/skills/virtuoso-gui-debug/`):

| 组件 | 能力 |
|------|------|
| **Executor** | `fake` (离线回放) / `live` (vcli 驱动) / `local` (xdotool) |
| **Router** | SKILL → Shortcut → X11 → Vision (视觉 fallback) |
| **Verifier** | passed / failed / skipped / unavailable |
| **Recovery** | risk-class aware retry，非幂等操作不重试 |

**ontology_v3 新增概念**:
- `gui_scenario` — JSON DSL 场景定义
- `gui_executor` — fake/live/local 执行器选择
- `gui_verifier_result` — 验证结果语义
- `gui_recovery_policy` — 风险感知重试策略
- `x11_operation` — xdotool 底层操作

### 评估指标

- **约束发现率**: 82% (关键词精确匹配)
- **假阳性率**: 0% (无误触发)
- **响应时间**: <10ms (本地 JSON)
- **术语准确率**: 80%

### 已知限制

1. 词序敏感 — "returns nil" 不匹配 "nil returned"
2. 术语覆盖率 41% — 需要更多轨迹积累
3. 部分关键词过于技术化 (如 "SFE-868")

详见 `.evoontology/visualizations/ontology-layer-explorer.html` (607KB)
