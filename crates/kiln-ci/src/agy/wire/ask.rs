//! What agy asks of kiln (A47, A50): to go ahead with a tool call, a question of its own, a form. kiln answers a
//! request by its mode's policy, or asks a person, and answers with agy's own options.

use std::collections::{BTreeMap, BTreeSet};

use serde_json::{Map, Value, json};

use super::settings::Mode;
use super::{Process, RpcError, bound, trim};

/// What kiln does with a request to go ahead (A47).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Disposition {
    Allow,
    Ask,
    Deny,
}

/// A47: whether a call is one of kiln's own MCP tools: `rawInput.ServerName` is `kiln` and `rawInput.ToolName` one of
/// `tools`, or, with neither a server name nor a `CommandLine`, its title is `Run mcp_kiln_<tool>` (ACP:186-202,
/// `kiln` where upstream's rule names `t3-code`).
pub fn kiln_tool(tool_call: &Value, tools: &[&str]) -> bool {
    let raw = tool_call.get("rawInput").filter(|v| v.is_object());
    if let Some(server) = raw.and_then(|r| r.get("ServerName")) {
        return server.as_str() == Some("kiln") && raw.and_then(|r| r.get("ToolName")).and_then(Value::as_str).is_some_and(|t| tools.contains(&t));
    }
    if raw.and_then(|r| r.get("CommandLine")).is_some_and(Value::is_string) {
        return false;
    }
    let title = trim(tool_call.get("title").and_then(Value::as_str).unwrap_or(""));
    let tool = title.strip_prefix("Run mcp_kiln_").map(|t| t.strip_suffix('?').unwrap_or(t));
    tool.is_some_and(|t| !t.is_empty() && t.chars().all(|c| c.is_ascii_alphanumeric() || c == '_') && tools.contains(&t))
}

/// A47: upstream's policy for a request to go ahead, with no sandbox and no approval policy, as kiln runs agy. Reads,
/// searches and thinking go ahead; approval-required (kiln's Ask, and its Plan) asks the rest; Auto-accept edits takes
/// edits, deletes and moves; full access takes all. In Auto and Auto-accept edits kiln's own tools go ahead, and Auto
/// asks everything else, reads included (ACP:204-220; packages/provider-acp/src/server/clientPolicy.ts:77-202). A
/// person's limits in kiln come first, as upstream's sandbox does.
pub fn disposition(mode: Mode, kind: Option<&str>, kiln_tool: bool) -> Disposition {
    let kind = kind.unwrap_or("other");
    let base = if matches!(kind, "read" | "search" | "think") {
        Disposition::Allow
    } else {
        match mode {
            Mode::Plan | Mode::Ask => Disposition::Ask,
            Mode::AcceptEdits if !matches!(kind, "edit" | "delete" | "move") => Disposition::Ask,
            Mode::AcceptEdits | Mode::Auto | Mode::Bypass => Disposition::Allow,
        }
    };
    if matches!(mode, Mode::Auto | Mode::AcceptEdits) && kiln_tool {
        Disposition::Allow
    } else if mode == Mode::Auto {
        Disposition::Ask
    } else {
        base
    }
}

/// `{"outcome":{"outcome":"cancelled"}}`.
pub fn cancelled() -> Value {
    json!({"outcome": {"outcome": "cancelled"}})
}

fn selected(option: Option<&str>) -> Value {
    option.map_or_else(cancelled, |id| json!({"outcome": {"outcome": "selected", "optionId": id}}))
}

/// The first option of `kind`'s id (ADAPTER:1644-1655).
fn option_of<'a>(options: &'a [Value], kind: &str) -> Option<&'a str> {
    options.iter().find(|o| o.get("kind").and_then(Value::as_str) == Some(kind)).and_then(|o| o.get("optionId")).and_then(Value::as_str)
}

/// A47: kiln's own answer: allow picks `allow_once`, else `allow_always`; deny picks `reject_once`; with none of them
/// `cancelled` (ADAPTER:1657-1665, 7460-7479).
pub fn auto_answer(options: &[Value], allow: bool) -> Value {
    if allow { selected(option_of(options, "allow_once").or_else(|| option_of(options, "allow_always"))) } else { selected(option_of(options, "reject_once")) }
}

/// What kiln offers a person for a request to go ahead, beside Cancel, which it always offers (PROTO:97-122).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Offer {
    /// Allow once: there's an `allow_once`.
    pub once: bool,
    /// Allow for the conversation: there's an `allow_always`.
    pub always: bool,
    /// What agy warns of that allow, cut to 512 characters.
    pub warning: Option<String>,
    /// Deny: there's a `reject_once`.
    pub deny: bool,
}

/// A47: what kiln offers for `options`: each kind's first option with an id (PROTO:97-122).
pub fn offer(options: &[Value]) -> Offer {
    let with = |kind: &str| options.iter().find(|o| o.get("kind").and_then(Value::as_str) == Some(kind) && o.get("optionId").and_then(Value::as_str).is_some_and(|id| !trim(id).is_empty()));
    let always = with("allow_always");
    let warning = always.and_then(|o| o.pointer("/_meta/agy.security.warning")).and_then(|w| {
        let text = |k: &str| w.get(k).and_then(Value::as_str).map(trim).filter(|t| !t.is_empty());
        text("message").or_else(|| text("title")).map(|t| bound(t, 512))
    });
    Offer { once: with("allow_once").is_some(), always: always.is_some(), warning, deny: with("reject_once").is_some() }
}

/// A person's answer to a request to go ahead.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Choice {
    Allow,
    /// Allow for the conversation.
    Always,
    Deny,
    Cancel,
}

/// A47: what kiln answers for a person's choice. Allow picks `allow_once`; for the conversation, `allow_always`, else
/// `allow_once`, and as Allow where it wasn't offered; Deny picks `reject_once`; an answer with no such option, and
/// Cancel, send `cancelled` (ADAPTER:7532-7557).
pub fn answer(options: &[Value], offered: &Offer, choice: Choice) -> Value {
    match choice {
        Choice::Cancel => cancelled(),
        Choice::Always if offered.always => selected(option_of(options, "allow_always").or_else(|| option_of(options, "allow_once"))),
        Choice::Allow | Choice::Always => selected(option_of(options, "allow_once")),
        Choice::Deny => selected(option_of(options, "reject_once")),
    }
}

/// A47: agy asks a question with a permission request whose call's id starts `interaction_`: its options are the
/// choices, not approvals (PROTO:68-73).
pub fn is_question(request: &Value) -> bool {
    request.pointer("/toolCall/toolCallId").and_then(Value::as_str).is_some_and(|id| id.starts_with("interaction_"))
}

/// One of agy's questions: its words and its choices, each an option's id and label.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Question {
    pub text: String,
    pub choices: Vec<(String, String)>,
}

impl Question {
    /// What kiln shows a person for each choice: its label, with its id where two choices share one, so each can be
    /// told from the others as upstream tells them by id (PROTO:151-162).
    pub fn labels(&self) -> Vec<String> {
        let shared = |label: &str| self.choices.iter().filter(|(_, l)| l == label).count() > 1;
        self.choices.iter().map(|(id, label)| if shared(label) { format!("{label} ({id})") } else { label.clone() }).collect()
    }
}

/// A47: agy's question, or none where it can't be asked: no options, or an id blank or twice (PROTO:138-164).
pub fn question(request: &Value) -> Option<Question> {
    if !is_question(request) {
        return None;
    }
    let options = request.get("options").and_then(Value::as_array).filter(|o| !o.is_empty())?;
    let mut ids = BTreeSet::new();
    let mut choices = Vec::new();
    for o in options {
        let id = o.get("optionId").and_then(Value::as_str)?;
        if trim(id).is_empty() || !ids.insert(id) {
            return None;
        }
        choices.push((id.to_owned(), label(o)));
    }
    let text = request.pointer("/toolCall/title").and_then(Value::as_str).map(trim).filter(|t| !t.is_empty()).unwrap_or("Choose an option.");
    Some(Question { text: bound(text, 8_000), choices })
}

fn label(option: &Value) -> String {
    let name = option.get("name").and_then(Value::as_str).map(trim).unwrap_or("");
    bound(if name.is_empty() { option.get("optionId").and_then(Value::as_str).unwrap_or("") } else { name }, 512)
}

/// A47: what kiln answers agy's question: the option whose id the answer is, else the one option labelled so; with
/// neither, `cancelled`. An answer is a string or a list of one (PROTO:166-185; ADAPTER:7408-7427).
pub fn question_answer(request: &Value, answer: &Value) -> Value {
    let Some(q) = question(request) else { return cancelled() };
    let value = match answer {
        Value::String(s) => Some(s.as_str()),
        Value::Array(items) if items.len() == 1 => items.first().and_then(Value::as_str),
        _ => None,
    };
    let Some(value) = value else { return cancelled() };
    if let Some((id, _)) = q.choices.iter().find(|(id, _)| id == value) {
        return selected(Some(id));
    }
    let mut labelled = q.choices.iter().filter(|(_, l)| l == value);
    match (labelled.next(), labelled.next()) {
        (Some((id, _)), None) => selected(Some(id)),
        _ => cancelled(),
    }
}

/// A47: what kiln answers agy's question where a person picked the choice shown as `label` ([`Question::labels`]): that
/// choice's own id, whatever other choice's id or label it is. Upstream's choices carry ids, and so do their answers
/// (PROTO:151-185).
pub fn question_pick(request: &Value, label: &str) -> Value {
    let Some(q) = question(request) else { return cancelled() };
    let id = q.labels().iter().position(|l| l == label).and_then(|i| q.choices.get(i)).map(|(id, _)| id.clone());
    match id {
        Some(id) => selected(Some(&id)),
        None => question_answer(request, &json!(label)),
    }
}

/// ACP 1's elicitation methods, whose replies nest the result (CLIENT:956-979).
const NESTED: [&str; 2] = ["session/elicitation", "_session/elicitation"];

/// A50: whether a request of agy's is an elicitation.
pub fn elicits(method: &str) -> bool {
    method == "elicitation/create" || NESTED.contains(&method)
}

/// What kiln does with an elicitation (A50).
#[derive(Debug, Clone, PartialEq)]
pub enum Elicit {
    /// Answered at once, with this result.
    Reply(Value),
    Refuse(RpcError),
    /// Its form's questions go to a person.
    Ask(Form),
}

/// A50: an elicitation, before a person sees it. A mode kiln didn't advertise is refused (a conversation advertises
/// `form` alone); a URL is declined, as is a form with no schema or one kiln can't ask; a helper serves none
/// (CLIENT:869-893, 980-1006; ADAPTER:7576-7700).
pub fn elicitation(process: Process, method: &str, params: &Value) -> Elicit {
    let mode = params.get("mode").and_then(Value::as_str);
    if method == "elicitation/create" {
        let Some(mode) = mode else { return Elicit::Refuse(RpcError::invalid_params(format!("Invalid payload for ACP extension method '{method}'."))) };
        let advertised = process == Process::Conversation && mode == "form";
        if matches!(mode, "form" | "url") && !advertised {
            return Elicit::Refuse(RpcError::invalid_params(format!("Elicitation mode '{mode}' was not advertised by the client.")));
        }
    }
    if process == Process::Helper {
        return Elicit::Refuse(RpcError::method_not_found(method));
    }
    let decline = || Elicit::Reply(json!({"action": "decline"}));
    if mode != Some("form") {
        return decline();
    }
    let Some(schema) = params.get("requestedSchema") else { return decline() };
    let message = params.get("message").and_then(Value::as_str).unwrap_or("");
    let allow_other = params.pointer("/_meta/cognition.ai~1allowOther").and_then(Value::as_bool) == Some(true);
    Form::parse(schema, message, allow_other).map_or_else(decline, Elicit::Ask)
}

/// A50: the reply to an elicitation of `method`: ACP 1's methods nest it, as `{"action":{"action":"decline"}}`
/// (CLIENT:956-979).
pub fn elicitation_reply(method: &str, result: Value) -> Value {
    if NESTED.contains(&method) { json!({"action": result}) } else { result }
}

/// A50: a form's answer: none (unanswered, or a required field left without a valid answer) cancels it, else its
/// content is accepted (ADAPTER:7660-7695).
pub fn form_answer(form: &Form, answers: Option<&Map<String, Value>>) -> Value {
    match answers.and_then(|a| form.content(a)) {
        Some(content) => json!({"action": "accept", "content": content}),
        None => json!({"action": "cancel"}),
    }
}

#[derive(Debug, Clone, PartialEq)]
enum Field {
    Text,
    Number { integer: bool },
    Boolean,
    Choice(BTreeSet<String>),
    Multi { values: BTreeSet<String>, min: f64, max: f64 },
}

/// One of a form's choices.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FormOption {
    pub label: String,
    pub description: String,
    pub value: String,
}

/// A question a form asks.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FormQuestion {
    pub id: String,
    pub header: String,
    pub question: String,
    pub options: Vec<FormOption>,
    /// Typed text answers it (a text or number field, a choice with a free-text field, or any choice where agy
    /// takes other answers).
    pub custom: bool,
    pub multi: bool,
    /// A text field that may be left empty.
    pub optional: bool,
}

/// A50: an elicitation's form, as upstream reads its schema (packages/provider-acp/src/server/elicitationForm.ts).
#[derive(Debug, Clone, PartialEq)]
pub struct Form {
    fields: Vec<(String, Field)>,
    required: BTreeSet<String>,
    /// A choice's free-text companion, `<id>__other` (OMP's ask dialog).
    companions: BTreeMap<String, String>,
    allow_other: bool,
    pub questions: Vec<FormQuestion>,
}

impl Form {
    /// The form, or none where a field can't be asked (elicitationForm.ts:181-241).
    pub fn parse(schema: &Value, message: &str, allow_other: bool) -> Option<Form> {
        let schema = schema.as_object();
        let required: BTreeSet<String> = schema.and_then(|s| s.get("required")).and_then(Value::as_array).into_iter().flatten().filter_map(Value::as_str).map(str::to_owned).collect();
        let properties = schema.and_then(|s| s.get("properties")).and_then(Value::as_object);
        let mut fields = Vec::new();
        let mut parsed = Vec::new();
        for (id, property) in js_entries(properties) {
            let property = property.as_object()?;
            let (field, options) = parse_field(property)?;
            if text(&Value::String(id.clone())).as_deref() != Some(id.as_str()) {
                return None;
            }
            fields.push((id.clone(), field));
            parsed.push((id, property, options));
        }
        let kind = |id: &str| fields.iter().find(|(f, _)| f == id).map(|(_, k)| k);
        let mut companions = BTreeMap::new();
        for (id, field) in &fields {
            let companion = format!("{id}__other");
            if matches!(field, Field::Choice(_)) && kind(&companion) == Some(&Field::Text) && !required.contains(id) && !required.contains(&companion) {
                companions.insert(id.clone(), companion);
            }
        }
        let folded: BTreeSet<&String> = companions.values().collect();
        let mut questions = Vec::new();
        for (id, property, options) in &parsed {
            if folded.contains(id) {
                continue;
            }
            let field = kind(id);
            let title = text_of(property, "title");
            let description = text_of(property, "description");
            let fallback_header = || format!("Question {}", questions.len() + 1);
            // agy's `ask_question` puts each question in `title` without `description` and puts only a
            // summary count in `message` (PROTO:187-208). Promote `title` to `question` when `description`
            // is absent so every question keeps its real prompt text.
            let (header, question) = match (title, description) {
                (Some(t), None) => (fallback_header(), t),
                (Some(t), Some(d)) => (t, d),
                (None, Some(d)) => (fallback_header(), d),
                (None, None) => (fallback_header(), message.to_owned()),
            };
            questions.push(FormQuestion {
                id: id.clone(),
                header,
                question,
                options: options.clone(),
                custom: matches!(field, Some(Field::Text | Field::Number { .. })) || companions.contains_key(id) || (allow_other && matches!(field, Some(Field::Choice(_)))),
                multi: matches!(field, Some(Field::Multi { .. })),
                optional: field == Some(&Field::Text) && !required.contains(id),
            });
        }
        Some(Form { fields, required, companions, allow_other, questions })
    }

    /// The content for `answers`, by question id, typed as the schema says: an answer that doesn't fit is dropped, and
    /// none where a required field is left without one (elicitationForm.ts:243-265).
    pub fn content(&self, answers: &Map<String, Value>) -> Option<Map<String, Value>> {
        let folded: BTreeSet<&String> = self.companions.values().collect();
        let mut out = Map::new();
        for (id, field) in &self.fields {
            if folded.contains(id) {
                continue;
            }
            let answer = answers.get(id);
            match (answer.and_then(|a| typed(field, a)), answer) {
                (Some(typed), _) => {
                    out.insert(id.clone(), typed);
                }
                (None, Some(Value::String(s))) if self.allow_other && matches!(field, Field::Choice(_)) && !trim(s).is_empty() => {
                    out.insert(id.clone(), Value::String(s.clone()));
                }
                (None, Some(Value::String(s))) if self.companions.contains_key(id) => {
                    if let Some(companion) = self.companions.get(id) {
                        out.insert(companion.clone(), Value::String(s.clone()));
                    }
                }
                _ if self.required.contains(id) => return None,
                _ => {}
            }
        }
        Some(out)
    }
}

/// `Object.entries`' order: names that are array indexes first, ascending, then the rest as they came.
fn js_entries(properties: Option<&Map<String, Value>>) -> Vec<(String, &Value)> {
    let index = |k: &str| (k == "0" || (!k.starts_with('0') && !k.is_empty() && k.bytes().all(|b| b.is_ascii_digit()))).then(|| k.parse::<u32>().ok().filter(|n| *n < u32::MAX)).flatten();
    let mut entries: Vec<(String, &Value)> = properties.into_iter().flatten().map(|(k, v)| (k.clone(), v)).collect();
    entries.sort_by_key(|(k, _)| index(k).map_or((1, 0), |n| (0, n)));
    entries
}

/// A string, trimmed, that isn't blank (elicitationForm.ts:35-37).
fn text(v: &Value) -> Option<String> {
    v.as_str().map(trim).filter(|t| !t.is_empty()).map(str::to_owned)
}

fn text_of(o: &Map<String, Value>, key: &str) -> Option<String> {
    o.get(key).and_then(text)
}

fn parse_field(property: &Map<String, Value>) -> Option<(Field, Vec<FormOption>)> {
    let present = |k: &str| property.get(k).filter(|v| !v.is_null());
    match property.get("type").and_then(Value::as_str) {
        Some("string") => {
            if present("enum").is_none() && present("oneOf").is_none() {
                return Some((Field::Text, Vec::new()));
            }
            let options = match property.get("oneOf") {
                Some(Value::Array(entries)) => choice_options(entries)?,
                _ => enum_options(property.get("enum"))?,
            };
            Some((Field::Choice(options.iter().map(|o| o.value.clone()).collect()), options))
        }
        Some("array") => {
            let items = property.get("items").and_then(Value::as_object);
            let options = match items {
                Some(items) if items.get("type").and_then(Value::as_str) == Some("string") => enum_options(items.get("enum"))?,
                Some(items) if items.get("type").is_none() => choice_options(items.get("anyOf").and_then(Value::as_array)?)?,
                _ => return None,
            };
            let values: BTreeSet<String> = options.iter().map(|o| o.value.clone()).collect();
            let min = property.get("minItems").and_then(Value::as_f64).unwrap_or(0.0);
            let max = property.get("maxItems").and_then(Value::as_f64).unwrap_or(f64::INFINITY);
            let size = f64::from(u32::try_from(values.len()).unwrap_or(u32::MAX));
            if max == 0.0 || min > max || min > size {
                return None;
            }
            Some((Field::Multi { values, min, max }, options))
        }
        Some("boolean") => Some((
            Field::Boolean,
            vec![
                FormOption { label: "true".into(), description: "Yes".into(), value: "true".into() },
                FormOption { label: "false".into(), description: "No".into(), value: "false".into() },
            ],
        )),
        Some(kind @ ("number" | "integer")) => Some((Field::Number { integer: kind == "integer" }, Vec::new())),
        _ => None,
    }
}

/// Every entry as a titled option (`{const, title}`), or none (elicitationForm.ts:39-47, 72-79).
fn choice_options(entries: &[Value]) -> Option<Vec<FormOption>> {
    if entries.is_empty() {
        return None;
    }
    entries
        .iter()
        .map(|entry| {
            let o = entry.as_object()?;
            let value = o.get("const")?.as_str()?.to_owned();
            let label = text_of(o, "title").or_else(|| text_of(o, "const"))?;
            Some(FormOption { description: text_of(o, "description").unwrap_or_else(|| label.clone()), label, value })
        })
        .collect()
}

/// Plain string values, labelled by themselves where that's readable and distinct, else quoted
/// (elicitationForm.ts:49-70).
fn enum_options(entries: Option<&Value>) -> Option<Vec<FormOption>> {
    let values: Vec<&str> = entries?.as_array().filter(|e| !e.is_empty())?.iter().map(Value::as_str).collect::<Option<_>>()?;
    let mut counts: BTreeMap<&str, usize> = BTreeMap::new();
    for v in &values {
        *counts.entry(trim(v)).or_default() += 1;
    }
    let quoted = |v: &str| Value::String(v.to_owned()).to_string();
    let mut options: Vec<FormOption> = values
        .iter()
        .map(|v| {
            let plain = trim(v);
            let label = if !plain.is_empty() && counts.get(plain) == Some(&1) { plain.to_owned() } else { quoted(v) };
            FormOption { description: label.clone(), label, value: (*v).to_owned() }
        })
        .collect();
    let labels: BTreeSet<&String> = options.iter().map(|o| &o.label).collect();
    if labels.len() != options.len() {
        for o in &mut options {
            o.label = quoted(&o.value);
            o.description = o.label.clone();
        }
    }
    Some(options)
}

/// An answer typed as its field asks, or none (elicitationForm.ts:138-177).
fn typed(field: &Field, answer: &Value) -> Option<Value> {
    match field {
        Field::Text => answer.as_str().map(|s| Value::String(s.to_owned())),
        Field::Boolean => match answer {
            Value::Bool(b) => Some(Value::Bool(*b)),
            Value::String(s) if s == "true" => Some(Value::Bool(true)),
            Value::String(s) if s == "false" => Some(Value::Bool(false)),
            _ => None,
        },
        Field::Number { integer } => {
            let n = match answer {
                Value::Number(n) => n.as_f64(),
                Value::String(s) if !trim(s).is_empty() => js_number(trim(s)),
                _ => None,
            }
            .filter(|n| n.is_finite())?;
            if *integer && n.fract() != 0.0 {
                return None;
            }
            Some(if n.fract() == 0.0 && n.abs() < 9_007_199_254_740_992.0 { json!(n as i64) } else { json!(n) })
        }
        Field::Choice(values) => answer.as_str().filter(|s| values.contains(*s)).map(|s| Value::String(s.to_owned())),
        Field::Multi { values, min, max } => {
            let items = answer.as_array()?;
            let mut seen = BTreeSet::new();
            let picked: Vec<Value> = items.iter().filter_map(Value::as_str).filter(|s| values.contains(*s) && seen.insert(*s)).map(|s| Value::String(s.to_owned())).collect();
            let count = f64::from(u32::try_from(picked.len()).unwrap_or(u32::MAX));
            if picked.is_empty() && !items.is_empty() {
                return None;
            }
            (count >= *min && count <= *max).then_some(Value::Array(picked))
        }
    }
}

/// JS's `Number(text)` for trimmed, non-blank text: a decimal, or `0x`, `0o` and `0b` numbers.
fn js_number(text: &str) -> Option<f64> {
    let radix = |prefix: [&str; 2], radix: u32| prefix.iter().find_map(|p| text.strip_prefix(p)).map(|d| u64::from_str_radix(d, radix).ok().map(|n| n as f64));
    if let Some(n) = radix(["0x", "0X"], 16).or_else(|| radix(["0o", "0O"], 8)).or_else(|| radix(["0b", "0B"], 2)) {
        return n;
    }
    let decimal = text.trim_start_matches(['+', '-']);
    if decimal.chars().any(|c| c.is_ascii_alphabetic() && !matches!(c, 'e' | 'E')) {
        return None;
    }
    text.parse::<f64>().ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    const TOOLS: [&str; 2] = ["agents_send", "plans_get"];

    #[test]
    fn agy_t3code_a47_policy_by_mode_and_kind() {
        use Disposition::{Allow, Ask};
        let d = |mode, kind| disposition(mode, Some(kind), false);
        // ACP test :104-113: agy's Auto asks about what it sends, reads included.
        assert_eq!((d(Mode::Auto, "execute"), d(Mode::Auto, "read")), (Ask, Ask));
        assert_eq!([d(Mode::Ask, "read"), d(Mode::Ask, "search"), d(Mode::Ask, "think"), d(Mode::Ask, "edit"), d(Mode::Ask, "execute")], [Allow, Allow, Allow, Ask, Ask]);
        assert_eq!([d(Mode::Plan, "read"), d(Mode::Plan, "edit")], [Allow, Ask]);
        assert_eq!([d(Mode::AcceptEdits, "edit"), d(Mode::AcceptEdits, "delete"), d(Mode::AcceptEdits, "move"), d(Mode::AcceptEdits, "execute"), d(Mode::AcceptEdits, "fetch")], [Allow, Allow, Allow, Ask, Ask]);
        assert_eq!([d(Mode::Bypass, "execute"), d(Mode::Bypass, "edit")], [Allow, Allow]);
        assert_eq!(disposition(Mode::Ask, None, false), Ask, "no kind is `other`");
    }

    #[test]
    fn agy_t3code_a47_kilns_own_tools_run_unasked_in_auto_and_accept_edits_alone() {
        // ACP test :137-176, `kiln` for `t3-code`.
        let call = |title: &str, raw: Option<Value>| {
            let mut c = json!({"toolCallId": "call-1", "title": title, "kind": "execute"});
            if let (Some(raw), Some(o)) = (raw, c.as_object_mut()) {
                o.insert("rawInput".into(), raw);
            }
            c
        };
        for own in [call("Run mcp_kiln_agents_send?", None), call("MCP Tool plans_get", Some(json!({"ServerName": "kiln", "ToolName": "plans_get"})))] {
            assert!(kiln_tool(&own, &TOOLS), "{own}");
            assert_eq!([disposition(Mode::Auto, Some("execute"), true), disposition(Mode::AcceptEdits, Some("execute"), true)], [Disposition::Allow, Disposition::Allow]);
            assert_eq!(disposition(Mode::Ask, Some("execute"), true), Disposition::Ask);
        }
        for other in [
            call("Running preview_status", None),
            call("Run mcp_github_create_issue", None),
            call("MCP Tool plans_get", Some(json!({"ServerName": "other", "ToolName": "plans_get"}))),
            call("Run mcp_kiln_plans_get", Some(json!({"CommandLine": "Run mcp_kiln_plans_get"}))),
            call("Run mcp_kiln_unknown", None),
        ] {
            assert!(!kiln_tool(&other, &TOOLS), "{other}");
        }
    }

    fn options() -> Vec<Value> {
        // PROTO test :129-137.
        vec![
            json!({"optionId": "remember-this-command", "name": "Allow always", "kind": "allow_always"}),
            json!({"optionId": "run-this-time", "name": "Allow", "kind": "allow_once"}),
            json!({"optionId": "stop-this-command", "name": "Deny", "kind": "reject_once"}),
        ]
    }

    #[test]
    fn agy_t3code_a47_kilns_own_answers_pick_once_before_always() {
        assert_eq!(auto_answer(&options(), true), json!({"outcome": {"outcome": "selected", "optionId": "run-this-time"}}));
        assert_eq!(auto_answer(&options(), false), json!({"outcome": {"outcome": "selected", "optionId": "stop-this-command"}}));
        let always_only = vec![json!({"optionId": "a", "kind": "allow_always"}), json!({"optionId": "r", "kind": "reject_always"})];
        assert_eq!(auto_answer(&always_only, true), json!({"outcome": {"outcome": "selected", "optionId": "a"}}));
        assert_eq!(auto_answer(&always_only, false), cancelled(), "deny never picks reject_always");
    }

    #[test]
    fn agy_t3code_a47_offers_and_answers_with_agys_warning() {
        // PROTO test :139-174.
        let mut risky = options();
        if let Some(o) = risky.first_mut() {
            *o = json!({"optionId": "remember-this-command", "name": "Allow Always (risky)", "kind": "allow_always", "_meta": {"agy.security.warning": {"severity": "high", "risk": "prompt_injection", "title": "Allowing always can be risky", "message": "Untrusted files could re-run this action without asking."}}});
        }
        assert_eq!(offer(&risky), Offer { once: true, always: true, warning: Some("Untrusted files could re-run this action without asking.".into()), deny: true });
        assert_eq!(offer(&options()).warning, None);
        let long = vec![json!({"optionId": "a", "kind": "allow_always", "_meta": {"agy.security.warning": {"title": "w".repeat(600)}}})];
        assert_eq!(offer(&long).warning.map(|w| (w.len(), w.ends_with("..."))), Some((512, true)));
        assert_eq!(offer(&[json!({"optionId": " ", "kind": "allow_once"})]), Offer::default(), "a blank id isn't offered");
        let o = offer(&options());
        let pick = |choice| answer(&options(), &o, choice);
        assert_eq!([pick(Choice::Allow), pick(Choice::Always), pick(Choice::Deny), pick(Choice::Cancel)], [auto_answer(&options(), true), json!({"outcome": {"outcome": "selected", "optionId": "remember-this-command"}}), auto_answer(&options(), false), cancelled()]);
        // Allow for the conversation where it wasn't offered counts as Allow once.
        let once_only = vec![json!({"optionId": "y", "kind": "allow_once"})];
        assert_eq!(answer(&once_only, &offer(&once_only), Choice::Always), json!({"outcome": {"outcome": "selected", "optionId": "y"}}));
        assert_eq!(answer(&once_only, &offer(&once_only), Choice::Deny), cancelled());
    }

    fn question_request() -> Value {
        // PROTO test :79-91.
        json!({"sessionId": "session-1", "toolCall": {"toolCallId": "interaction_9960062f", "status": "pending", "title": "Which result label should be used for the verification?", "rawInput": {}}, "options": [{"optionId": "1", "name": "Verified", "kind": "allow_once"}, {"optionId": "2", "name": "Needs review", "kind": "allow_once"}]})
    }

    #[test]
    fn agy_t3code_a47_questions_go_back_as_their_option_ids() {
        let request = question_request();
        assert_eq!(question(&request), Some(Question { text: "Which result label should be used for the verification?".into(), choices: vec![("1".into(), "Verified".into()), ("2".into(), "Needs review".into())] }));
        // PROTO test :192-205.
        for a in [json!("1"), json!(["1"]), json!("Verified")] {
            assert_eq!(question_answer(&request, &a), json!({"outcome": {"outcome": "selected", "optionId": "1"}}), "{a}");
        }
        // :219-232: a label two options share answers neither.
        let mut same = request.clone();
        if let Some(options) = same.get_mut("options").and_then(Value::as_array_mut) {
            for o in options.iter_mut().filter_map(Value::as_object_mut) {
                o.insert("name".into(), json!("Same label"));
            }
        }
        assert_eq!(question_answer(&same, &json!("Same label")), cancelled());
        assert_eq!(question_answer(&same, &json!("2")), json!({"outcome": {"outcome": "selected", "optionId": "2"}}));
        // :234-240.
        for a in [Value::Null, json!(""), json!("arbitrary answer"), json!([]), json!(["1", "2"]), json!({"answer": "1"}), json!(1)] {
            assert_eq!(question_answer(&request, &a), cancelled(), "{a}");
        }
        // :242-252.
        let mut dup = request.clone();
        if let Some(id) = dup.pointer_mut("/options/1/optionId") {
            *id = json!("1");
        }
        assert_eq!(question(&dup), None);
        // :254-275: the text is bounded without splitting a character, the ids kept.
        let mut long = request.clone();
        if let Some(title) = long.pointer_mut("/toolCall/title") {
            *title = json!(format!("{}\u{1f9ea}\u{1f680} continued", "Q".repeat(7_994)));
        }
        if let Some(options) = long.get_mut("options") {
            *options = json!([{"optionId": "stable-choice", "name": format!("{}\u{1f9ea}\u{1f680} continued", "O".repeat(506)), "kind": "allow_once"}]);
        }
        let q = question(&long);
        assert_eq!(q.as_ref().map(|q| q.text.clone()), Some(format!("{}\u{1f9ea}...", "Q".repeat(7_994))));
        assert_eq!(q.map(|q| q.choices), Some(vec![("stable-choice".into(), format!("{}\u{1f9ea}...", "O".repeat(506)))]));
    }

    #[test]
    fn agy_t3code_a47_a_picked_choice_goes_back_as_its_own_id_whatever_its_label() {
        // The second choice's label is the first's id.
        let mut crossed = question_request();
        if let Some(options) = crossed.get_mut("options") {
            *options = json!([{"optionId": "2", "name": "First", "kind": "allow_once"}, {"optionId": "x", "name": "2", "kind": "allow_once"}]);
        }
        assert_eq!(question(&crossed).map(|q| q.labels()), Some(vec!["First".into(), "2".into()]));
        assert_eq!(question_pick(&crossed, "2"), json!({"outcome": {"outcome": "selected", "optionId": "x"}}));
        // Two choices with one label are told apart by their ids.
        let mut same = question_request();
        if let Some(options) = same.get_mut("options").and_then(Value::as_array_mut) {
            for o in options.iter_mut().filter_map(Value::as_object_mut) {
                o.insert("name".into(), json!("Same label"));
            }
        }
        assert_eq!(question(&same).map(|q| q.labels()), Some(vec!["Same label (1)".into(), "Same label (2)".into()]));
        assert_eq!(question_pick(&same, "Same label (2)"), json!({"outcome": {"outcome": "selected", "optionId": "2"}}));
        assert_eq!(question_pick(&same, "Same label"), cancelled());
        assert_eq!(question_pick(&question_request(), "nothing it offered"), cancelled());
    }

    #[test]
    fn agy_t3code_a50_elicitations_by_mode_and_method() {
        let form = json!({"mode": "form", "message": "Pick", "requestedSchema": {"type": "object", "properties": {"answer": {"type": "string", "enum": ["a", "b"]}}, "required": ["answer"]}});
        let refused = |e: Elicit| match e {
            Elicit::Refuse(err) => Some((err.code, err.message)),
            _ => None,
        };
        assert_eq!(refused(elicitation(Process::Conversation, "elicitation/create", &json!({"mode": "url", "url": "https://x", "elicitationId": "e"}))), Some((-32602, "Elicitation mode 'url' was not advertised by the client.".into())));
        assert_eq!(refused(elicitation(Process::Helper, "elicitation/create", &form)), Some((-32602, "Elicitation mode 'form' was not advertised by the client.".into())));
        assert!(matches!(elicitation(Process::Conversation, "elicitation/create", &form), Elicit::Ask(_)));
        for method in NESTED {
            assert_eq!(elicitation(Process::Conversation, method, &json!({"mode": "url", "url": "https://x", "elicitationId": "e"})), Elicit::Reply(json!({"action": "decline"})));
            assert_eq!(elicitation_reply(method, json!({"action": "decline"})), json!({"action": {"action": "decline"}}));
        }
        assert_eq!(elicitation(Process::Conversation, "session/elicitation", &json!({"mode": "form", "message": "m"})), Elicit::Reply(json!({"action": "decline"})), "no schema");
        assert_eq!(elicitation(Process::Conversation, "session/elicitation", &json!({"mode": "form", "requestedSchema": {"properties": {"x": {"type": "object"}}}})), Elicit::Reply(json!({"action": "decline"})), "a field kiln can't ask");
        assert_eq!(elicitation_reply("elicitation/create", json!({"action": "cancel"})), json!({"action": "cancel"}));
        let Elicit::Ask(form) = elicitation(Process::Conversation, "elicitation/create", &form) else { return };
        assert_eq!(form_answer(&form, None), json!({"action": "cancel"}));
        let answers: Map<String, Value> = [("answer".to_owned(), json!("b"))].into_iter().collect();
        assert_eq!(form_answer(&form, Some(&answers)), json!({"action": "accept", "content": {"answer": "b"}}));
        assert_eq!(form_answer(&form, Some(&Map::new())), json!({"action": "cancel"}), "a required field unanswered");
    }

    #[test]
    fn agy_t3code_a50_enum_labels_stay_readable_and_distinct() {
        // packages/provider-acp/src/server/elicitationForm.test.ts:6-46.
        for array in [false, true] {
            for (values, labels) in [
                (vec![" padded ", "", "plain"], vec!["padded", "\"\"", "plain"]),
                (vec![" a", "a", "b"], vec!["\" a\"", "\"a\"", "b"]),
                (vec![" a", "a", "\"a\""], vec!["\" a\"", "\"a\"", "\"\\\"a\\\"\""]),
            ] {
                let property = if array { json!({"type": "array", "items": {"type": "string", "enum": values}}) } else { json!({"type": "string", "enum": values}) };
                let form = Form::parse(&json!({"type": "object", "properties": {"answer": property}, "required": ["answer"]}), "Choose", false);
                let q = form.as_ref().and_then(|f| f.questions.first());
                assert_eq!(q.map(|q| q.options.iter().map(|o| o.label.as_str()).collect::<Vec<_>>()), Some(labels.clone()));
                assert_eq!(q.map(|q| q.options.iter().map(|o| o.value.as_str()).collect::<Vec<_>>()), Some(values.clone()));
                assert_eq!(q.map(|q| (q.custom, q.multi)), Some((false, array)));
                for v in &values {
                    let answer = if array { json!([v]) } else { json!(v) };
                    let answers: Map<String, Value> = [("answer".to_owned(), answer.clone())].into_iter().collect();
                    assert_eq!(form.as_ref().and_then(|f| f.content(&answers)), Some([("answer".to_owned(), answer)].into_iter().collect()));
                }
            }
        }
    }

    #[test]
    fn agy_t3code_a50_a_choices_free_text_companion_is_one_question() {
        // elicitationForm.test.ts:48-106.
        let ask = |q: &str, h: &str| json!({"type": "string", "title": q, "description": h, "oneOf": [{"const": "Yes", "title": "Yes"}, {"const": "No", "title": "No"}]});
        let schema = json!({"type": "object", "properties": {"q0": ask("Use Postgres for the new service?", "Database"), "q0__other": {"type": "string", "title": "Other (type your own)"}, "q1": ask("Deploy to staging first?", "Deploy"), "q1__other": {"type": "string", "title": "Other (type your own)"}}});
        let form = Form::parse(&schema, "Answer 2 questions", false);
        assert_eq!(form.as_ref().map(|f| f.questions.iter().map(|q| q.header.ends_with('?') || q.question.ends_with('?')).collect::<Vec<_>>()), Some(vec![true, true]));
        let answers: Map<String, Value> = [("q0".to_owned(), json!("Yes")), ("q1".to_owned(), json!("Only on Fridays"))].into_iter().collect();
        assert_eq!(form.and_then(|f| f.content(&answers)), Some([("q0".to_owned(), json!("Yes")), ("q1__other".to_owned(), json!("Only on Fridays"))].into_iter().collect()));
        let multi = Form::parse(&json!({"type": "object", "properties": {"q0": {"type": "array", "title": "Databases?", "items": {"anyOf": [{"const": "Postgres"}]}}, "q0__other": {"type": "string", "title": "Other (type your own)"}}}), "Databases?", false);
        assert_eq!(multi.as_ref().map(|f| f.questions.iter().map(|q| (q.id.as_str(), q.optional)).collect::<Vec<_>>()), Some(vec![("q0", false), ("q0__other", true)]));
        let answers: Map<String, Value> = [("q0".to_owned(), json!(["Postgres"])), ("q0__other".to_owned(), json!("SQLite"))].into_iter().collect();
        assert_eq!(multi.and_then(|f| f.content(&answers)), Some(answers));
    }

    #[test]
    fn agy_t3code_a50_numbers_and_booleans_are_typed_as_js_reads_them() {
        let form = Form::parse(&json!({"properties": {"n": {"type": "integer"}, "f": {"type": "number"}, "b": {"type": "boolean"}}}), "m", false);
        let content = |n: Value, f: Value, b: Value| form.as_ref().and_then(|form| form.content(&[("n".to_owned(), n), ("f".to_owned(), f), ("b".to_owned(), b)].into_iter().collect()));
        assert_eq!(content(json!(" 0x10 "), json!("1.5e1"), json!("true")), Some([("n".to_owned(), json!(16)), ("f".to_owned(), json!(15)), ("b".to_owned(), json!(true))].into_iter().collect()));
        assert_eq!(content(json!("1.5"), json!("Infinity"), json!("yes")), Some(Map::new()), "answers that don't fit are dropped");
    }

    #[test]
    fn agy_t3code_ask_question_promotes_title_when_description_absent() {
        // PROTO:187-208: agy's ask_question puts each question in `title` with no `description`
        // and only a summary count in `message`.
        let schema = json!({
            "type": "object",
            "properties": {
                "q0": {"type": "string", "title": "Which database should we use?", "oneOf": [{"const": "Postgres", "title": "Postgres"}]},
                "q1": {"type": "string", "title": "Deploy to staging first?", "description": "Pick staging policy", "oneOf": [{"const": "Yes", "title": "Yes"}]},
                "q2": {"type": "string"}
            }
        });
        let form = Form::parse(&schema, "Answer 3 questions", false);
        let got = form.as_ref().map(|f| f.questions.iter().map(|q| (q.header.as_str(), q.question.as_str())).collect::<Vec<_>>());
        assert_eq!(
            got,
            Some(vec![
                ("Question 1", "Which database should we use?"),
                ("Deploy to staging first?", "Pick staging policy"),
                ("Question 3", "Answer 3 questions"),
            ])
        );
    }
}
