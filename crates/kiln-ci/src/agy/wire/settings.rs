//! A42-A45: the settings kiln writes to agy's session, in A43's order. Each is decided with the session as it is
//! when its turn comes, since one write can change the next one's current value: written only with
//! `session/set_config_option`, skipped where it's already so, and never `session/set_model`.

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use super::{RpcError, trim};

/// kiln's permission modes for agy (A44): upstream's runtime modes, approval-required, auto-accept edits, Auto and
/// full access, and Plan (ACP:156-236).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum Mode {
    Plan,
    /// Approval required: agy's `default`.
    Ask,
    AcceptEdits,
    Auto,
    /// Full access.
    Bypass,
}

impl Mode {
    /// A mode by agy's own id, as kiln offers agy's modes: `default` asks.
    pub fn of_agy(id: &str) -> Option<Mode> {
        match id {
            "plan" => Some(Mode::Plan),
            "default" => Some(Mode::Ask),
            "accept-edits" => Some(Mode::AcceptEdits),
            "auto" => Some(Mode::Auto),
            _ => None,
        }
    }
}

/// A config option's value.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum ConfigValue {
    Text(String),
    Flag(bool),
}

impl ConfigValue {
    fn json(&self) -> Value {
        match self {
            ConfigValue::Text(t) => json!(t),
            ConfigValue::Flag(b) => json!(b),
        }
    }
}

/// A write to agy's session (A42).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Write {
    Config { id: String, value: ConfigValue },
    /// `session/set_mode`, where agy reports modes but offers no mode option.
    Mode { id: String },
}

impl Write {
    /// Its method and params: a boolean option's carries `"type":"boolean"`, last, as its schema has it (RT:2270-2284,
    /// 2958-2962; packages/effect-acp/src/_generated/schema.gen.ts:2962-2980).
    pub fn request(&self, session: &str) -> (&'static str, Value) {
        match self {
            Write::Config { id, value: ConfigValue::Flag(b) } => ("session/set_config_option", json!({"sessionId": session, "configId": id, "value": b, "type": "boolean"})),
            Write::Config { id, value: ConfigValue::Text(t) } => ("session/set_config_option", json!({"sessionId": session, "configId": id, "value": t})),
            Write::Mode { id } => ("session/set_mode", json!({"sessionId": session, "modeId": id})),
        }
    }
}

/// A setting kiln wants of agy's session.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum Want {
    Model(String),
    /// The thinking level: the option of category `thought_level` (ACP:246-252).
    Thinking(String),
    Option { id: String, value: ConfigValue },
    Mode(Mode),
    /// agy's plan mode, for kiln's Plan.
    Plan,
}

/// A43: what kiln wants of a session, in upstream's order: the model, the other options (the thinking level first),
/// the mode, then a plan switch (ADAPTER:8176-8453).
pub fn wants(model: Option<&str>, thinking: Option<&str>, options: &[(String, ConfigValue)], mode: Option<Mode>) -> Vec<Want> {
    let mut out: Vec<Want> = model.filter(|m| !m.is_empty()).map(|m| Want::Model(m.to_owned())).into_iter().collect();
    out.extend(thinking.filter(|t| !t.is_empty()).map(|t| Want::Thinking(t.to_owned())));
    out.extend(options.iter().map(|(id, value)| Want::Option { id: id.clone(), value: value.clone() }));
    if let Some(mode) = mode {
        out.push(Want::Mode(mode));
        if mode == Mode::Plan {
            out.push(Want::Plan);
        }
    }
    out
}

/// What a person picked for a conversation. All of it is written as its session opens, and again before a turn's first
/// prompt where it isn't what was written last (A43; ADAPTER:8455-8462, 9563-9589).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Selection {
    pub model: Option<String>,
    pub thinking: Option<String>,
    pub options: Vec<(String, ConfigValue)>,
    /// None asks.
    pub mode: Option<Mode>,
}

impl Selection {
    pub fn mode(&self) -> Mode {
        self.mode.unwrap_or(Mode::Ask)
    }

    /// An option that isn't the model, the thinking level or the mode.
    pub fn option(&mut self, id: &str, value: ConfigValue) {
        match self.options.iter_mut().find(|(i, _)| i == id) {
            Some((_, v)) => *v = value,
            None => self.options.push((id.to_owned(), value)),
        }
    }

    pub fn wants(&self) -> Vec<Want> {
        wants(self.model.as_deref(), self.thinking.as_deref(), &self.options, Some(self.mode()))
    }
}

/// agy's own mode for a kiln mode (A44).
fn agy_mode(mode: Mode) -> &'static str {
    match mode {
        Mode::Plan => "plan",
        Mode::Auto => "auto",
        Mode::Ask | Mode::AcceptEdits | Mode::Bypass => "default",
    }
}

/// A44: kiln's mode at a turn's end, where agy changed its own in it, as it does when it leaves Plan once its plan is
/// approved: writing kiln's again would undo that (ADAPTER:8633-8664). `mode` is kiln's, `left` agy's as kiln last left
/// it, `live` agy's now, and `before` kiln's as agy last changed its own, which it has again where agy goes back. None
/// where agy's is as kiln left it, or isn't one of kiln's.
pub fn changed(mode: Mode, before: Option<Mode>, left: Option<&str>, live: &str) -> Option<Mode> {
    if left? == live || agy_mode(mode) == live {
        return None;
    }
    before.filter(|b| agy_mode(*b) == live).or_else(|| Mode::of_agy(live))
}

/// What one want comes to now.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Step {
    Write(Write),
    /// It's already so.
    Current,
    /// The session has no such option or value: skipped, as upstream skips it (ADAPTER:8303-8340).
    Absent,
}

/// A session's modes (packages/provider-acp/src/server/runtimeModel.ts:451-494).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Modes {
    pub current: String,
    pub available: Vec<String>,
}

impl Modes {
    /// Its mode option's, where it has one, else a session answer's `modes`.
    pub fn read(modes: Option<&Value>, config: &[Value]) -> Option<Modes> {
        let (current, available): (Option<&str>, Vec<&str>) = match mode_option(config) {
            Some(option) => (option.get("currentValue").and_then(Value::as_str), choices(option).into_iter().filter(|(_, name)| !trim(name).is_empty()).map(|(id, _)| id).collect()),
            None => {
                let modes = modes?;
                let available = modes.get("availableModes").and_then(Value::as_array).into_iter().flatten().filter(|m| m.get("name").and_then(Value::as_str).is_some_and(|n| !trim(n).is_empty())).filter_map(|m| m.get("id").and_then(Value::as_str)).collect();
                (modes.get("currentModeId").and_then(Value::as_str), available)
            }
        };
        let current = current.map(trim).filter(|c| !c.is_empty())?;
        let available: Vec<String> = available.into_iter().map(trim).filter(|id| !id.is_empty()).map(str::to_owned).collect();
        (!available.is_empty()).then(|| Modes { current: current.to_owned(), available })
    }
}

fn mode_option(config: &[Value]) -> Option<&Value> {
    config.iter().find(|c| c.get("category").and_then(Value::as_str) == Some("mode") && c.get("type").and_then(Value::as_str) == Some("select"))
}

/// A select's choices, groups flattened: each `(value, name)`.
fn choices(option: &Value) -> Vec<(&str, &str)> {
    fn entry(e: &Value) -> Option<(&str, &str)> {
        e.get("value").and_then(Value::as_str).map(|v| (v, e.get("name").and_then(Value::as_str).unwrap_or("")))
    }
    option
        .get("options")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .flat_map(|e| if e.get("value").is_some() { entry(e).into_iter().collect::<Vec<_>>() } else { e.get("options").and_then(Value::as_array).into_iter().flatten().filter_map(entry).collect() })
        .collect()
}

/// A45: a session's models, its `model` option's choices flattened (ACP:238-244).
pub fn models(config: &[Value]) -> Vec<String> {
    config.iter().find(|c| c.get("id").and_then(Value::as_str) == Some("model") && c.get("type").and_then(Value::as_str) == Some("select")).map(|o| choices(o).into_iter().map(|(v, _)| v.to_owned()).collect()).unwrap_or_default()
}

/// A45: its thinking levels: the select of category `thought_level` (ACP:246-252).
pub fn thinking(config: &[Value]) -> Option<&Value> {
    config.iter().find(|c| c.get("category").and_then(Value::as_str) == Some("thought_level")).filter(|c| c.get("type").and_then(Value::as_str) == Some("select"))
}

/// The longest listed model a legacy id is one of: runtime 1.3's `gemini-3.8-flash-high` is 1.4's `gemini-3.8-flash`
/// (ACP:254-266).
fn family<'a>(listed: &'a [String], model: &str) -> Option<&'a str> {
    listed.iter().filter(|f| model.strip_prefix(f.as_str()).is_some_and(|rest| rest.starts_with('-'))).max_by_key(|f| f.len()).map(String::as_str)
}

/// A42, A44, A45: one want, given the session's config options and its modes now.
pub fn step(config: &[Value], modes: Option<&Modes>, want: &Want) -> Result<Step, RpcError> {
    match want {
        Want::Model(model) => {
            let listed = models(config);
            if listed.iter().any(|m| m == model) {
                let id = config
                    .iter()
                    .find(|c| c.get("category").and_then(Value::as_str) == Some("model") && c.get("type").and_then(Value::as_str) == Some("select"))
                    .and_then(|c| c.get("id").and_then(Value::as_str))
                    .map(trim)
                    .filter(|id| !id.is_empty())
                    .unwrap_or("model");
                return set_config(config, id, &ConfigValue::Text(model.clone()), false);
            }
            if family(&listed, model).is_some() {
                return set_config(config, "model", &ConfigValue::Text(model.clone()), true);
            }
            Err(RpcError::invalid_params(format!("Antigravity model '{model}' is unavailable for this Google account. Select an available model.")))
        }
        Want::Thinking(level) => match thinking(config).and_then(|o| o.get("id")).and_then(Value::as_str) {
            Some(id) => option(config, id, &ConfigValue::Text(level.clone())),
            None => Ok(Step::Absent),
        },
        Want::Option { id, value } => option(config, id, value),
        Want::Mode(mode) => {
            let auto = modes.is_some_and(|m| m.available.iter().any(|id| id == "auto"));
            set_mode(config, modes, if *mode == Mode::Auto && auto { "auto" } else { "default" })
        }
        Want::Plan => {
            let Some(plan) = modes.and_then(|m| m.available.iter().find(|id| plan_mode(id))) else { return Ok(Step::Absent) };
            set_mode(config, modes, plan)
        }
    }
}

/// `plan`, or `architect`, after any `#` (ADAPTER:1638-1642).
fn plan_mode(id: &str) -> bool {
    matches!(id.rsplit('#').next(), Some("plan" | "architect"))
}

/// An option as a turn's selection sets it: one the session lacks, or a value it doesn't list, is skipped
/// (ADAPTER:8303-8340).
fn option(config: &[Value], id: &str, value: &ConfigValue) -> Result<Step, RpcError> {
    let Some(found) = config.iter().find(|c| c.get("id").and_then(Value::as_str) == Some(id)) else { return Ok(Step::Absent) };
    if found.get("type").and_then(Value::as_str) == Some("select")
        && let ConfigValue::Text(v) = value
        && !choices(found).iter().any(|(c, _)| c == v)
    {
        return Ok(Step::Absent);
    }
    set_config(config, id, value, false)
}

/// The mode agy runs in, as the runtime sets it: skipped where it's current; `session/set_mode` where agy has modes but
/// no mode option (RT:2948-2978).
fn set_mode(config: &[Value], modes: Option<&Modes>, id: &str) -> Result<Step, RpcError> {
    if modes.is_some_and(|m| m.current == id) {
        return Ok(Step::Current);
    }
    match mode_option(config) {
        None if modes.is_some() => Ok(Step::Write(Write::Mode { id: id.to_owned() })),
        option => set_config(config, option.and_then(|o| o.get("id")).and_then(Value::as_str).unwrap_or("mode"), &ConfigValue::Text(id.to_owned()), false),
    }
}

/// `setConfigOption`: a value the option doesn't take is refused here with `-32602`, unless it's unlisted on purpose,
/// and one already current is skipped (RT:1902-1958, 2248-2308, 3028-3040).
fn set_config(config: &[Value], id: &str, value: &ConfigValue, unlisted: bool) -> Result<Step, RpcError> {
    let Some(found) = config.iter().find(|c| c.get("id").and_then(Value::as_str).map(trim) == Some(trim(id)).filter(|t| !t.is_empty())) else {
        return Ok(Step::Write(Write::Config { id: id.to_owned(), value: value.clone() }));
    };
    let shown = found.get("id").and_then(Value::as_str).unwrap_or(id);
    let refuse = |expected: String| RpcError::invalid_params(format!("Invalid value {} for session config option \"{shown}\": {expected}", value.json()));
    let current = found.get("currentValue");
    let is_current = if found.get("type").and_then(Value::as_str) == Some("boolean") {
        let ConfigValue::Flag(b) = value else { return Err(refuse("expected boolean".into())) };
        current == Some(&json!(b))
    } else {
        let ConfigValue::Text(v) = value else { return Err(refuse("expected string".into())) };
        let allowed: Vec<&str> = choices(found).into_iter().map(|(c, _)| c).collect();
        if !unlisted && !allowed.contains(&v.as_str()) {
            return Err(refuse(format!("expected one of {}", allowed.join(", "))));
        }
        current.and_then(Value::as_str).is_some_and(|c| trim(c) == trim(v))
    };
    Ok(if is_current { Step::Current } else { Step::Write(Write::Config { id: id.to_owned(), value: value.clone() }) })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// agy 1.5.14's options after `session/new` (docs/research/agy-acp/live-1.5.14-macos-arm64.log:12).
    fn agy() -> Vec<Value> {
        let names = |ids: &[&str]| ids.iter().map(|v| json!({"value": v, "name": v})).collect::<Vec<_>>();
        vec![
            json!({"id": "model", "name": "Model", "category": "model", "type": "select", "currentValue": "gemini-4-neon", "options": names(&["gemini-4-neon", "gemini-4-carbon", "gemini-3.8-flash", "claude-opus-5-5", "gpt-oss-120b-medium"])}),
            json!({"id": "thought_level", "name": "Thinking Level", "category": "thought_level", "type": "select", "currentValue": "high", "options": names(&["low", "medium", "high", "xhigh"])}),
            json!({"id": "mode", "name": "Mode", "category": "mode", "type": "select", "currentValue": "default", "options": names(&["default", "accept-edits", "auto", "plan"])}),
        ]
    }

    fn write(id: &str, value: &str) -> Result<Step, RpcError> {
        Ok(Step::Write(Write::Config { id: id.into(), value: ConfigValue::Text(value.into()) }))
    }

    #[test]
    fn agy_t3code_a43_settings_go_model_then_options_then_mode_then_plan() {
        assert_eq!(
            wants(Some("gemini-3.8-flash"), Some("low"), &[("speed".into(), ConfigValue::Flag(true))], Some(Mode::Plan)),
            vec![Want::Model("gemini-3.8-flash".into()), Want::Thinking("low".into()), Want::Option { id: "speed".into(), value: ConfigValue::Flag(true) }, Want::Mode(Mode::Plan), Want::Plan]
        );
        assert_eq!(wants(None, None, &[], Some(Mode::Ask)), vec![Want::Mode(Mode::Ask)]);
    }

    #[test]
    fn agy_t3code_a42_writes_are_set_config_option_and_current_values_are_skipped() {
        let config = agy();
        let modes = Modes::read(None, &config);
        assert_eq!(step(&config, modes.as_ref(), &Want::Model("gemini-3.8-flash".into())), write("model", "gemini-3.8-flash"));
        assert_eq!(step(&config, modes.as_ref(), &Want::Model("gemini-4-neon".into())), Ok(Step::Current));
        assert_eq!(step(&config, modes.as_ref(), &Want::Thinking("low".into())), write("thought_level", "low"));
        assert_eq!(step(&config, modes.as_ref(), &Want::Thinking("high".into())), Ok(Step::Current));
        assert_eq!(step(&config, modes.as_ref(), &Want::Thinking("ultra".into())), Ok(Step::Absent), "a value the session doesn't list is skipped");
        assert_eq!(step(&config, modes.as_ref(), &Want::Option { id: "speed".into(), value: ConfigValue::Text("fast".into()) }), Ok(Step::Absent));
        let flag = vec![json!({"id": "deep", "type": "boolean", "currentValue": false})];
        let written = step(&flag, None, &Want::Option { id: "deep".into(), value: ConfigValue::Flag(true) });
        assert_eq!(written.as_ref().ok().and_then(|s| match s { Step::Write(w) => Some(w.request("s1")), _ => None }), Some(("session/set_config_option", json!({"sessionId": "s1", "configId": "deep", "type": "boolean", "value": true}))));
        assert_eq!(step(&flag, None, &Want::Option { id: "deep".into(), value: ConfigValue::Text("yes".into()) }).err().map(|e| (e.code, e.message)), Some((-32602, "Invalid value \"yes\" for session config option \"deep\": expected boolean".into())));
    }

    #[test]
    fn agy_t3code_a42_a_write_puts_its_keys_in_its_schemas_order() {
        // packages/effect-acp/src/_generated/schema.gen.ts:2962-2980 (a boolean's `type` comes last).
        let line = |w: Write| {
            let (method, params) = w.request("s1");
            super::super::request(4, method, params).to_string()
        };
        let config = |value| Write::Config { id: "deep".into(), value };
        assert_eq!(line(config(ConfigValue::Flag(true))), r#"{"jsonrpc":"2.0","method":"session/set_config_option","params":{"sessionId":"s1","configId":"deep","value":true,"type":"boolean"},"id":4}"#);
        assert_eq!(line(config(ConfigValue::Text("on".into()))), r#"{"jsonrpc":"2.0","method":"session/set_config_option","params":{"sessionId":"s1","configId":"deep","value":"on"},"id":4}"#);
        assert_eq!(line(Write::Mode { id: "plan".into() }), r#"{"jsonrpc":"2.0","method":"session/set_mode","params":{"sessionId":"s1","modeId":"plan"},"id":4}"#);
    }

    #[test]
    fn agy_t3code_a45_an_unlisted_model_is_refused_unless_its_a_listed_family() {
        // ACP test :234-252 and :273-295.
        let config = agy();
        for model in ["gemini-removed", "Gemini saved", "gemini-4-neon[reasoning=high]"] {
            assert_eq!(step(&config, None, &Want::Model(model.into())).err().map(|e| (e.code, e.message)), Some((-32602, format!("Antigravity model '{model}' is unavailable for this Google account. Select an available model."))));
        }
        // 1.3's ids go as they are, unlisted: the longest listed id plus `-` wins (probe-1.5.14.md).
        assert_eq!(step(&config, None, &Want::Model("gemini-3.8-flash-high".into())), write("model", "gemini-3.8-flash-high"));
        let grouped = vec![json!({"id": "model", "category": "model", "type": "select", "currentValue": "a", "options": [{"group": "g", "name": "G", "options": [{"value": "a", "name": "A"}, {"value": "a-b", "name": "AB"}]}]})];
        assert_eq!(step(&grouped, None, &Want::Model("a-b".into())), write("model", "a-b"), "grouped choices are listed");
        assert_eq!(family(&models(&grouped), "a-b-c"), Some("a-b"));
    }

    #[test]
    fn agy_t3code_a44_kilns_modes_go_to_agy_as_default_or_auto() {
        // ACP:156-184 and ACP test :92-102.
        let config = agy();
        let modes = Modes::read(None, &config);
        for mode in [Mode::Ask, Mode::AcceptEdits, Mode::Bypass, Mode::Plan] {
            assert_eq!(step(&config, modes.as_ref(), &Want::Mode(mode)), Ok(Step::Current), "{mode:?} is agy's default");
        }
        assert_eq!(step(&config, modes.as_ref(), &Want::Mode(Mode::Auto)), write("mode", "auto"));
        assert_eq!(step(&config, modes.as_ref(), &Want::Plan), write("mode", "plan"));
        let mut without_auto = agy();
        if let Some(options) = without_auto.get_mut(2).and_then(|m| m.get_mut("options")) {
            *options = json!([{"value": "default", "name": "Default"}, {"value": "accept-edits", "name": "Accept edits"}, {"value": "plan", "name": "Plan"}]);
        }
        let modes = Modes::read(None, &without_auto);
        assert_eq!(step(&without_auto, modes.as_ref(), &Want::Mode(Mode::Auto)), Ok(Step::Current), "Auto is default where agy offers none");
        // Plan, then leaving it: the mode goes back to default.
        let mut planning = agy();
        if let Some(current) = planning.get_mut(2).and_then(|m| m.get_mut("currentValue")) {
            *current = json!("plan");
        }
        let modes = Modes::read(None, &planning);
        assert_eq!(step(&planning, modes.as_ref(), &Want::Mode(Mode::Ask)), write("mode", "default"));
        assert_eq!(step(&planning, modes.as_ref(), &Want::Plan), Ok(Step::Current));
        assert_eq!(Mode::of_agy("accept-edits"), Some(Mode::AcceptEdits));
    }

    #[test]
    fn agy_t3code_a43_a_selection_is_written_whole_in_one_order_however_it_was_picked() {
        // ADAPTER:8176-8453: picked mode first, then thinking, then the model.
        let mut picked = Selection { mode: Some(Mode::Plan), ..Selection::default() };
        picked.thinking = Some("low".into());
        picked.option("speed", ConfigValue::Flag(false));
        picked.option("speed", ConfigValue::Flag(true));
        picked.model = Some("gemini-3.8-flash".into());
        assert_eq!(
            picked.wants(),
            vec![Want::Model("gemini-3.8-flash".into()), Want::Thinking("low".into()), Want::Option { id: "speed".into(), value: ConfigValue::Flag(true) }, Want::Mode(Mode::Plan), Want::Plan]
        );
        assert_eq!(Selection::default().wants(), vec![Want::Mode(Mode::Ask)]);
    }

    #[test]
    fn agy_t3code_a44_a_mode_agy_leaves_by_itself_isnt_put_back() {
        // ADAPTER:8633-8664.
        assert_eq!(changed(Mode::Plan, None, Some("plan"), "default"), Some(Mode::Ask), "it left Plan");
        assert_eq!(changed(Mode::Plan, None, Some("plan"), "plan"), None);
        assert_eq!(changed(Mode::Ask, None, Some("default"), "accept-edits"), Some(Mode::AcceptEdits));
        assert_eq!(changed(Mode::Auto, None, Some("default"), "default"), None, "agy offers no auto: kiln left it at default");
        assert_eq!(changed(Mode::Ask, None, Some("default"), "yolo"), None, "a mode kiln hasn't");
        assert_eq!(changed(Mode::Plan, None, None, "default"), None, "kiln hasn't set its session up");
        // Into Plan and out of it again by itself: kiln's mode is what it was.
        assert_eq!(changed(Mode::Bypass, None, Some("default"), "plan"), Some(Mode::Plan));
        assert_eq!(changed(Mode::Plan, Some(Mode::Bypass), Some("plan"), "default"), Some(Mode::Bypass));
    }

    #[test]
    fn agy_t3code_a42_set_mode_only_where_agy_has_modes_but_no_mode_option() {
        let modes_only = json!({"currentModeId": "default", "availableModes": [{"id": "default", "name": "Default"}, {"id": "auto", "name": "Auto"}]});
        let modes = Modes::read(Some(&modes_only), &[]);
        let written = step(&[], modes.as_ref(), &Want::Mode(Mode::Auto));
        assert_eq!(written.as_ref().ok().and_then(|s| match s { Step::Write(w) => Some(w.request("s1")), _ => None }), Some(("session/set_mode", json!({"sessionId": "s1", "modeId": "auto"}))));
        let mut refusing = agy();
        if let Some(options) = refusing.get_mut(2).and_then(|m| m.get_mut("options")) {
            *options = json!([{"value": "plan", "name": "Plan"}, {"value": "auto", "name": "Auto"}]);
        }
        if let Some(current) = refusing.get_mut(2).and_then(|m| m.get_mut("currentValue")) {
            *current = json!("plan");
        }
        let modes = Modes::read(None, &refusing);
        assert_eq!(step(&refusing, modes.as_ref(), &Want::Mode(Mode::Ask)).err().map(|e| e.message), Some("Invalid value \"default\" for session config option \"mode\": expected one of plan, auto".into()));
    }
}
