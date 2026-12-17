use std::collections::HashMap;
use std::fs;

use crate::client::bridge::VirtuosoClient;
use crate::client::editor::SchematicEditor;
use crate::client::schematic_ops::SchematicOps;
use crate::error::{Result, VirtuosoError};
use serde::Deserialize;
use serde_json::{json, Value};

/// Cadence symbol orientation. Exactly the 8 values SKILL accepts.
#[derive(Debug, Clone, Copy, Deserialize, clap::ValueEnum)]
#[clap(rename_all = "verbatim")]
pub enum Orient {
    R0,
    R90,
    R180,
    R270,
    MX,
    MY,
    MXR90,
    MYR90,
}

impl Orient {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::R0 => "R0",
            Self::R90 => "R90",
            Self::R180 => "R180",
            Self::R270 => "R270",
            Self::MX => "MX",
            Self::MY => "MY",
            Self::MXR90 => "MXR90",
            Self::MYR90 => "MYR90",
        }
    }
}

// ── Atomic commands ─────────────────────────────────────────────────

pub fn open(lib: &str, cell: &str, view: &str) -> Result<Value> {
    let client = VirtuosoClient::from_env()?;
    let skill = client.schematic.open_cellview(lib, cell, view);
    let r = client.execute_skill(&skill, None)?;
    Ok(json!({
        "status": if r.skill_ok() { "success" } else { "error" },
        "lib": lib, "cell": cell, "view": view,
        "output": r.output,
    }))
}

pub fn place(
    master: &str,
    name: &str,
    x: f64,
    y: f64,
    orient: Orient,
    params: &[(String, String)],
) -> Result<Value> {
    let (lib, cell) = master
        .split_once('/')
        .ok_or_else(|| VirtuosoError::Config("--master must be lib/cell format".into()))?;
    let client = VirtuosoClient::from_env()?;
    let mut ed = SchematicEditor::new(&client);
    ed.add_instance(lib, cell, "symbol", name, (x, y), orient.as_str());
    for (k, v) in params {
        ed.set_param(name, k, v);
    }
    let r = ed.execute()?;
    Ok(json!({
        "status": if r.skill_ok() { "success" } else { "error" },
        "instance": name, "master": master,
        "output": r.output,
    }))
}

pub fn wire_from_strings(net: &str, points: &[String]) -> Result<Value> {
    let pts: Vec<(f64, f64)> = points
        .iter()
        .map(|s| {
            let (x, y) = s
                .split_once(',')
                .ok_or_else(|| VirtuosoError::Config(format!("Point '{s}' must be x,y")))?;
            Ok((
                x.parse()
                    .map_err(|_| VirtuosoError::Config(format!("Bad x: {x}")))?,
                y.parse()
                    .map_err(|_| VirtuosoError::Config(format!("Bad y: {y}")))?,
            ))
        })
        .collect::<Result<Vec<_>>>()?;
    wire(net, &pts)
}

pub fn wire(net: &str, points: &[(f64, f64)]) -> Result<Value> {
    let client = VirtuosoClient::from_env()?;
    let skill = client.schematic.create_wire(points, net);
    let r = client.execute_skill(&skill, None)?;
    Ok(json!({
        "status": if r.skill_ok() { "success" } else { "error" },
        "net": net, "output": r.output,
    }))
}

pub fn conn(net: &str, from: &str, to: &str) -> Result<Value> {
    let (inst1, term1) = from
        .split_once(':')
        .ok_or_else(|| VirtuosoError::Config("--from must be inst:term format".into()))?;
    let (inst2, term2) = to
        .split_once(':')
        .ok_or_else(|| VirtuosoError::Config("--to must be inst:term format".into()))?;
    let client = VirtuosoClient::from_env()?;
    let mut ed = SchematicEditor::new(&client);
    ed.assign_net(inst1, term1, net);
    ed.assign_net(inst2, term2, net);
    let r = ed.execute()?;
    Ok(json!({
        "status": if r.skill_ok() { "success" } else { "error" },
        "net": net, "from": from, "to": to,
        "output": r.output,
    }))
}

pub fn label(net: &str, x: f64, y: f64) -> Result<Value> {
    let client = VirtuosoClient::from_env()?;
    let skill = client.schematic.create_wire_label(net, (x, y));
    let r = client.execute_skill(&skill, None)?;
    Ok(json!({
        "status": if r.skill_ok() { "success" } else { "error" },
        "net": net, "output": r.output,
    }))
}

pub fn pin(
    net: &str,
    pin_type: &str,
    x: f64,
    y: f64,
    orient: Option<&str>,
    sigtype: Option<&str>,
) -> Result<Value> {
    let client = VirtuosoClient::from_env()?;
    let skill = client
        .schematic
        .create_pin(net, pin_type, (x, y), orient, sigtype)?;
    let r = client.execute_skill(&skill, None)?;
    Ok(json!({
        "status": if r.skill_ok() { "success" } else { "error" },
        "net": net, "type": pin_type,
        "orient": orient.unwrap_or("R0"), "sigtype": sigtype,
        "output": r.output,
    }))
}

pub fn check() -> Result<Value> {
    let client = VirtuosoClient::from_env()?;
    let skill = client.schematic.check();
    let r = client.execute_skill(&skill, None)?;
    Ok(json!({
        "status": if r.skill_ok() { "success" } else { "error" },
        "output": r.output,
    }))
}

pub fn save() -> Result<Value> {
    let client = VirtuosoClient::from_env()?;
    let skill = client.schematic.save();
    let r = client.execute_skill(&skill, None)?;
    Ok(json!({
        "status": if r.skill_ok() { "success" } else { "error" },
        "output": r.output,
    }))
}

/// Create a short labeled net stub in a given direction.
///
/// direction: "right" | "left" | "up" | "down"
/// length: stub length in grid units (default 0.5)
/// cosmetic: "default" (0.0625, centerCenter) or "clean" (0.125, lowerCenter)
pub fn net_stub(
    net: &str,
    x: f64,
    y: f64,
    direction: &str,
    length: f64,
    cosmetic: &str,
) -> Result<Value> {
    let client = VirtuosoClient::from_env()?;
    let skill = client
        .schematic
        .create_net_stub(net, x, y, direction, length, cosmetic);
    let r = client.execute_skill_unchecked(&skill, None)?;
    Ok(json!({
        "status": if r.skill_ok() { "success" } else { "error" },
        "net": net,
        "direction": direction,
        "origin": [x, y],
        "output": r.output,
        "errors": r.errors,
    }))
}

/// Label an instance terminal (D/G/S/B) with a net name at the terminal's
/// precise pin center.
///
/// `already` distinguishes "the stub was drawn just now" from "the stub was
/// already there, labelled with this same net". Both are `success` — running a
/// build recipe twice must not look like a failure — but the caller counting
/// how much it changed needs to tell them apart. The SKILL marks the second
/// case with a leading `already:`; a stub carrying a *different* net name is an
/// error, not an `already`.
///
/// inst: "instance_name" (e.g. "M1")
/// term: terminal name (e.g. "D", "G", "S", "B")
/// net: net name to assign
/// cosmetic: "default" or "clean"
/// auto_rotate: infer label rotation from stub direction
pub fn label_term(
    inst: &str,
    term: &str,
    net: &str,
    cosmetic: &str,
    auto_rotate: bool,
) -> Result<Value> {
    let client = VirtuosoClient::from_env()?;
    let skill = client
        .schematic
        .label_instance_term(inst, term, net, cosmetic, auto_rotate);
    let r = client.execute_skill_unchecked(&skill, None)?;
    let ok = r.skill_ok();
    Ok(json!({
        "status": if ok { "success" } else { "error" },
        "instance": inst,
        "terminal": term,
        "net": net,
        "already": ok && r.output_unquoted().starts_with("already:"),
        "output": r.output,
        "errors": r.errors,
    }))
}

// ── Build (batch from JSON spec) ────────────────────────────────────

#[derive(Deserialize)]
pub struct SchematicSpec {
    pub target: SpecTarget,
    #[serde(default)]
    pub instances: Vec<SpecInstance>,
    #[serde(default)]
    pub connections: Vec<SpecConnection>,
    #[serde(default)]
    pub globals: Vec<SpecGlobal>,
    #[serde(default)]
    pub pins: Vec<SpecPin>,
}

#[derive(Deserialize)]
pub struct SpecTarget {
    pub lib: String,
    pub cell: String,
    #[serde(default = "default_view")]
    pub view: String,
}

fn default_view() -> String {
    "schematic".into()
}

#[derive(Deserialize)]
pub struct SpecInstance {
    pub name: String,
    pub master: String, // "lib/cell"
    #[serde(default)]
    pub x: f64,
    #[serde(default)]
    pub y: f64,
    #[serde(default = "default_orient")]
    pub orient: Orient,
    #[serde(default)]
    pub params: HashMap<String, String>,
}

fn default_orient() -> Orient {
    Orient::R0
}

#[derive(Deserialize)]
pub struct SpecConnection {
    pub net: String,
    pub from: String, // "inst:term"
    pub to: String,
}

#[derive(Deserialize)]
pub struct SpecGlobal {
    pub net: String,
    pub insts: Vec<String>, // ["M5:S", "M5:B"]
}

#[derive(Deserialize)]
pub struct SpecPin {
    pub net: String,
    #[serde(rename = "type")]
    pub pin_type: String,
    #[serde(default)]
    #[allow(dead_code)]
    pub connect: Option<String>, // "M2:G"
    #[serde(default)]
    pub x: f64,
    #[serde(default)]
    pub y: f64,
    /// Absent means R0, the same default the RPC and the CLI use.
    #[serde(default)]
    pub orient: Option<String>,
    /// Absent means the argument is not passed at all, so the terminal
    /// inherits a same-named wire's sigType — see `SchematicOps::create_pin`.
    #[serde(default)]
    pub sigtype: Option<String>,
}

fn placement_expression(inst: &SpecInstance) -> Result<String> {
    let Some((lib, cell)) = inst.master.split_once('/') else {
        return Err(VirtuosoError::Config(format!(
            "Instance {} master '{}' must be lib/cell",
            inst.name, inst.master
        )));
    };
    if lib.trim().is_empty() || cell.trim().is_empty() || cell.contains('/') {
        return Err(VirtuosoError::Config(format!(
            "Invalid master '{}'",
            inst.master
        )));
    }
    let ops = SchematicOps;
    let create = ops.create_instance(
        lib,
        cell,
        "symbol",
        &inst.name,
        (inst.x, inst.y),
        inst.orient.as_str(),
    );
    Ok(ops.bind_created(&create, &inst.name, &inst.params))
}

fn connection_assignments(spec: &SchematicSpec) -> Result<Vec<(String, String, String)>> {
    let mut seen = HashMap::new();
    let mut assignments = Vec::new();
    let pairs = spec
        .connections
        .iter()
        .flat_map(|c| [(&c.from, &c.net), (&c.to, &c.net)]);
    let globals = spec
        .globals
        .iter()
        .flat_map(|g| g.insts.iter().map(move |pin| (pin, &g.net)));
    for (endpoint, net) in pairs.chain(globals) {
        let Some((inst, term)) = endpoint.split_once(':') else {
            return Err(VirtuosoError::Config(format!("Bad endpoint '{endpoint}'")));
        };
        if inst.trim().is_empty() || term.trim().is_empty() || net.trim().is_empty() {
            return Err(VirtuosoError::Config(format!(
                "Invalid assignment '{endpoint}' to '{net}'"
            )));
        }
        if let Some(previous) = seen.insert(endpoint, net) {
            if previous != net {
                return Err(VirtuosoError::Config(format!(
                    "Conflicting nets for {endpoint}: {previous} and {net}"
                )));
            }
            continue;
        }
        assignments.push((inst.to_owned(), term.to_owned(), net.clone()));
    }
    Ok(assignments)
}

pub fn build(spec_path: &str) -> Result<Value> {
    let spec_str = fs::read_to_string(spec_path)
        .map_err(|e| VirtuosoError::Config(format!("Cannot read spec file {spec_path}: {e}")))?;
    let spec: SchematicSpec = serde_json::from_str(&spec_str)
        .map_err(|e| VirtuosoError::Config(format!("Invalid spec JSON: {e}")))?;

    let placement = spec
        .instances
        .iter()
        .map(placement_expression)
        .collect::<Result<Vec<_>>>()?;
    let assignments = connection_assignments(&spec)?;
    let client = VirtuosoClient::from_env()?;
    let mut ed = SchematicEditor::new(&client);
    for p in &spec.pins {
        ed.add_pin(
            &p.net,
            &p.pin_type,
            (p.x, p.y),
            p.orient.as_deref(),
            p.sigtype.as_deref(),
        )?;
    }

    let open_skill =
        client
            .schematic
            .open_cellview(&spec.target.lib, &spec.target.cell, &spec.target.view);
    let r = client.execute_skill(&open_skill, None)?;
    if !r.skill_ok() {
        return Err(VirtuosoError::Execution(format!(
            "Failed to open cellview: {}",
            r.output
        )));
    }

    let r = client.execute_operations(&placement)?;
    if !r.skill_ok() {
        return Err(VirtuosoError::Execution(format!(
            "Failed to place instances: {}",
            r.output
        )));
    }

    if !assignments.is_empty() {
        let script_file = tempfile::Builder::new()
            .prefix("rb_schematic_conn_")
            .suffix(".il")
            .tempfile()?;
        let helper = include_str!("../../resources/rb_connect_terminal.il");
        let script = SchematicOps::connection_script(&assignments);
        fs::write(script_file.path(), format!("{helper}\n{script}\n"))?;
        let path = script_file
            .path()
            .to_str()
            .ok_or_else(|| VirtuosoError::Config("SKILL path must be UTF-8".into()))?;
        client.load_il(path, false)?;
    }

    if !spec.pins.is_empty() {
        ed.execute()?.ok_or_exec("Create pins")?;
    }

    client
        .execute_skill(&client.schematic.save(), None)?
        .ok_or_exec("Save schematic")?;
    let r = client
        .execute_skill(&client.schematic.check(), None)?
        .ok_or_exec("Check schematic")?;

    Ok(json!({
        "status": "success",
        "target": format!("{}/{}/{}", spec.target.lib, spec.target.cell, spec.target.view),
        "instances": spec.instances.len(),
        "connections": spec.connections.len() + spec.globals.len(),
        "pins": spec.pins.len(),
        "check": r.output,
    }))
}

// ── Read commands ───────────────────────────────────────────────────

/// Parse SKILL JSON output: bridge returns `"\"[...]\""`  — strip outer quotes, unescape inner.
/// Returns `Err` if the output cannot be parsed as JSON after unescaping.
pub fn parse_skill_json(output: &str) -> Result<Value> {
    let s = output.trim_matches('"');
    if let Ok(v) = serde_json::from_str(s) {
        return Ok(v);
    }
    let unescaped = s.replace("\\\"", "\"").replace("\\\\", "\\");
    serde_json::from_str(&unescaped).map_err(|e| {
        VirtuosoError::Execution(format!(
            "Failed to parse SKILL JSON output: {e}. Raw: {output}"
        ))
    })
}

pub fn list_instances() -> Result<Value> {
    let client = VirtuosoClient::from_env()?;
    let skill = client.schematic.list_instances();
    let r = client.execute_skill(&skill, Some(client.read_timeout()))?;
    if !r.skill_ok() {
        return Err(VirtuosoError::Execution(format!(
            "Failed to list instances: {}",
            r.output
        )));
    }
    parse_skill_json(&r.output)
}

pub fn list_nets() -> Result<Value> {
    let client = VirtuosoClient::from_env()?;
    let skill = client.schematic.list_nets();
    let r = client.execute_skill(&skill, Some(client.read_timeout()))?;
    if !r.skill_ok() {
        return Err(VirtuosoError::Execution(format!(
            "Failed to list nets: {}",
            r.output
        )));
    }
    parse_skill_json(&r.output)
}

pub fn list_pins() -> Result<Value> {
    let client = VirtuosoClient::from_env()?;
    let skill = client.schematic.list_pins();
    let r = client.execute_skill(&skill, Some(client.read_timeout()))?;
    if !r.skill_ok() {
        return Err(VirtuosoError::Execution(format!(
            "Failed to list pins: {}",
            r.output
        )));
    }
    parse_skill_json(&r.output)
}

pub fn get_params(inst: &str) -> Result<Value> {
    let client = VirtuosoClient::from_env()?;
    let skill = client.schematic.get_instance_params(inst);
    let r = client.execute_skill(&skill, Some(client.read_timeout()))?;
    if !r.skill_ok() {
        return Err(VirtuosoError::Execution(format!(
            "Failed to get params for '{}': {}",
            inst, r.output
        )));
    }
    Ok(json!({"instance": inst, "params": parse_skill_json(&r.output)?}))
}

/// Set one CDF parameter of a schematic instance.
///
/// Routes through the typed RPC dispatcher (`schematic.set_param`) rather than
/// the raw-SKILL `execute_skill` path its read twin `get_params` uses. This
/// keeps the CLI and the RPC method on **one route**: both go through the
/// per-domain `permits_method` capability gate (Schematic, not Admin) and the
/// audit log, so `vcli schematic set-param` works under the default,
/// non-Admin capability set — the whole point of the typed surface.
pub fn set_param(inst: &str, param: &str, value: &str) -> Result<Value> {
    let client = VirtuosoClient::from_env()?;
    let request = crate::rpc::dispatcher::RpcRequest {
        method: "schematic.set_param".into(),
        params: json!({ "inst": inst, "param": param, "value": value }),
        api_key: std::env::var("VCLI_API_KEY").ok().filter(|k| !k.is_empty()),
    };
    let ctx = crate::context::CommandContext::new(crate::config::Config::from_env()?, None)?;
    crate::rpc::dispatcher::RpcDispatcher::new(ctx).dispatch(&client, request)
}

/// Polish net labels with cosmetic presets, auto-rotation, or offset repositioning.
///
/// preset: "readable" (fontSize 0.125, centerCenter) or "compact" (fontSize 0.0625, centerLeft)
/// auto_rotate: infer rotation from wire direction
/// offset: "small" (+5 DBU), "medium" (+10), "large" (+20)
pub fn polish_label(
    net: &str,
    preset: &str,
    auto_rotate: bool,
    offset: Option<&str>,
) -> Result<Value> {
    let client = VirtuosoClient::from_env()?;
    let skill = client
        .schematic
        .polish_labels(net, preset, auto_rotate, offset);
    let r = client.execute_skill_unchecked(&skill, None)?;
    let labels_updated = r.output_unquoted().parse::<usize>().unwrap_or(0);
    Ok(json!({
        "status": if r.skill_ok() { "success" } else { "error" },
        "net": net,
        "labels_updated": labels_updated,
        "preset": preset,
        "auto_rotate": auto_rotate,
        "offset": offset,
    }))
}

#[cfg(test)]
mod build_tests {
    use super::*;

    #[test]
    fn reuse_created_instance_without_skipping_cdf_validation() {
        let spec = serde_json::from_value(
            json!({"name":"M1","master":"lib/nmos","params":{"w":"2u","l":"1u"}}),
        )
        .unwrap();
        let body = placement_expression(&spec).unwrap();
        assert_eq!(body.matches("dbCreateInst(").count(), 1);
        assert_eq!(body.matches("inst = rbCreated").count(), 2);
        assert_eq!(body.matches("cdfGetInstCDF(").count(), 2);
        assert!(!body.contains("cv~>instances"));
        assert!(SchematicOps
            .set_instance_param("M1", "w", "1u")
            .contains("cv~>instances"));
    }

    #[test]
    fn validate_connections_before_open_and_coalesce_fanout() {
        let mut spec: SchematicSpec = serde_json::from_value(json!({
            "target": {"lib": "lib", "cell": "test"},
            "connections": [
                {"net": "a", "from": "M1:D", "to": "M2:G"},
                {"net": "a", "from": "M1:D", "to": "M3:G<1:0>"}
            ],
            "globals": [{"net": "a", "insts": ["M2:G"]}]
        }))
        .unwrap();
        let rows = connection_assignments(&spec).unwrap();
        assert_eq!(rows.len(), 3);
        assert_eq!(rows[2].1, "G<1:0>");
        spec.globals[0].net = "b".into();
        assert!(connection_assignments(&spec).is_err());
        for invalid in ["M4", "M4:", ":G", "M4: "] {
            spec.globals[0].insts[0] = invalid.into();
            assert!(connection_assignments(&spec).is_err());
        }
    }

    #[test]
    fn failed_stub_does_not_report_success_or_leave_unlabelled_wires() {
        let helper = include_str!("../../resources/rb_connect_terminal.il");
        assert!(helper.contains("unless(wires"));
        assert!(helper.contains("schCreateWireLabel(cv car(wires)"));
        assert!(helper.contains("unwindProtect("));
        assert!(helper.contains("unless(labelId"));
        assert!(helper.contains("foreach(wire wires dbDeleteObject(wire))"));
        assert!(!helper.contains("dbAddFigToFigGroup"));
    }

    #[test]
    fn index_once_and_check_each_connection() {
        let rows = vec![("M1".into(), "G".into(), "a\"b".into()); 1000];
        let body = SchematicOps::connection_script(&rows);
        assert_eq!(body.matches("cv~>instances").count(), 1);
        assert_eq!(body.matches("unless(RB_connectTerminal(").count(), 1000);
        assert_eq!(body.matches(r#""a\"b" rbIndex)"#).count(), 1000);
        assert_eq!(SchematicOps::connection_script(&[]), "t");
    }
}
