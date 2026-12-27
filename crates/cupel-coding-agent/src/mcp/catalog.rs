use std::borrow::Cow;
use std::fmt::Write as _;
use std::sync::atomic::{AtomicBool, Ordering};

use serde::Serialize;
use serde_json::{Value, json};
use sha2::{Digest as _, Sha256};

use crate::mcp::Server;
use crate::mcp::dispatch::WireValidators;
use crate::mcp::http::{MAX_REPLY_BYTES, WireTool};

pub(crate) const MAX_QUERY_BYTES: usize = 256;
const MAX_MATCHES: usize = 6;
const MAX_PYTHON_BYTES: usize = 12 * 1024;
const MAX_DECLARATION_BYTES: usize = 4 * 1024;
const MAX_INPUT_SCHEMA_HINT_BYTES: usize = 2 * 1024;
const MAX_HINT_FIELDS: usize = 64;
const MAX_TYPE_DEPTH: usize = 6;
const MAX_TYPE_NODES: usize = 48;
pub(super) const PYTHON_HEADER: &str = "from typing import NotRequired, TypedDict, TypeAlias, Union\n\n\
    JsonValue: TypeAlias = Union[None, bool, int, float, str, list[\"JsonValue\"], dict[str, \"JsonValue\"]]\n\
    McpBlock = TypedDict(\"McpBlock\", {\"type\": str, \"handle\": str, \"text\": NotRequired[str]})\n";

pub(super) struct CatalogTool {
    wire: WireTool,
    name: String,
    declaration: String,
    validators: Option<WireValidators>,
    // A snapshot belongs to one session connection (registration, endpoint and account).
    // Replacing the catalog or reconnecting creates fresh tools without approvals.
    session_read: AtomicBool,
}

impl CatalogTool {
    pub(super) fn wire(&self) -> &WireTool {
        &self.wire
    }

    pub(super) fn alias(&self) -> &str {
        &self.name
    }

    pub(super) fn declaration(&self) -> &str {
        &self.declaration
    }

    pub(super) fn validators(&self) -> Option<&WireValidators> {
        self.validators.as_ref()
    }

    pub(super) fn approve_session_read(&self) {
        self.session_read.store(true, Ordering::Relaxed);
    }

    pub(super) fn session_read_approved(&self) -> bool {
        self.session_read.load(Ordering::Relaxed)
    }

    pub(super) fn new(wire: WireTool, id: &str, server: &Server) -> Self {
        let validators = if wire.read_only()
            && server.stdio().is_none()
            && (server.direct_tools() || server.allow_read.contains(&wire.name))
            && (server.permissions().is_none() || wire.declared_read())
        {
            WireValidators::new(&wire).ok()
        } else {
            None
        };
        let (name, declaration) = if server.direct_tools() && validators.is_none() {
            (wire.name.clone(), String::new())
        } else {
            let name = python_alias(id, &wire.name);
            let declaration = declaration(&name, &wire);
            (name, declaration)
        };
        Self {
            wire,
            name,
            declaration,
            validators,
            session_read: AtomicBool::new(false),
        }
    }
}

fn python_alias(server: &str, wire_name: &str) -> String {
    let mut alias = format!(
        "{}_{}__",
        identifier_part(server),
        identifier_part(wire_name)
    );
    if !alias.starts_with(|ch: char| ch.is_ascii_alphabetic()) {
        alias.insert_str(0, "mcp");
    }

    let mut identity = Sha256::new();
    identity.update(server.len().to_string().as_bytes());
    identity.update(b":");
    identity.update(server.as_bytes());
    identity.update(wire_name.as_bytes());
    for byte in identity.finalize() {
        let _ = write!(alias, "{byte:02x}");
    }
    alias
}

fn identifier_part(name: &str) -> String {
    let mut part: String = name
        .chars()
        .take(48)
        .map(|ch| match ch {
            'A'..='Z' => ch.to_ascii_lowercase(),
            'a'..='z' | '0'..='9' => ch,
            _ => '_',
        })
        .collect();
    if part.is_empty() {
        part.push('_');
    }
    part
}

#[derive(Serialize)]
struct Match<'tool> {
    server: &'tool str,
    server_label: String,
    name: &'tool str,
    description: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    revision: Option<&'tool str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    python_name: Option<&'tool str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    call: Option<DirectCall>,
    #[serde(rename = "inputSchema")]
    input_schema: Cow<'tool, Value>,
    #[serde(rename = "inputSchemaPartial", skip_serializing_if = "Option::is_none")]
    input_schema_partial: Option<bool>,
}

#[derive(Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum DirectCall {
    Local,
    Read,
    Approval,
    Unavailable,
}

pub(super) struct ToolAccess<'tool> {
    pub call: Option<DirectCall>,
    pub revision: Option<&'tool str>,
}

#[derive(Serialize)]
pub(super) struct Description<'tool> {
    tools: Vec<Match<'tool>>,
    python: String,
    truncated: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    next_offset: Option<usize>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum View {
    Native,
    Code,
}

pub(super) fn describe<'tool>(
    tools: impl Iterator<Item = (&'tool str, &'tool CatalogTool, ToolAccess<'tool>)>,
    query: &str,
    offset: usize,
    view: View,
) -> Description<'tool> {
    let query = query.to_lowercase();
    let words: Vec<&str> = query.split_whitespace().collect();
    let mut result = Description {
        tools: Vec::new(),
        python: String::new(),
        truncated: false,
        next_offset: None,
    };
    let mut skipped = 0;
    let mut schema_bytes = 0;
    for (server, tool, access) in tools {
        let description = bounded_label(tool.wire.description.as_deref().unwrap_or_default(), 256);
        let haystack =
            format!("{server} {} {} {description}", tool.name, tool.wire.name).to_lowercase();
        if !words.iter().all(|word| haystack.contains(*word)) {
            continue;
        }
        if skipped < offset {
            skipped += 1;
            continue;
        }
        // Only native `run` binds aliases as functions. `code` passes them as data to mcp_read.
        let python = view == View::Native && (access.call.is_none() || access.revision.is_some());
        let schema = &tool.wire.input_schema;
        let (input_schema, input_schema_partial) =
            if access.call.is_some() || fits_input_hint(schema) {
                (Cow::Borrowed(schema), None)
            } else {
                (Cow::Owned(input_hint(schema)), Some(true))
            };
        schema_bytes += input_schema.to_string().len();
        if result.tools.len() == MAX_MATCHES
            || (!result.tools.is_empty() && schema_bytes > MAX_REPLY_BYTES)
            || (python
                && result.python.len() + tool.declaration.len() + PYTHON_HEADER.len()
                    > MAX_PYTHON_BYTES)
        {
            result.truncated = true;
            result.next_offset = Some(skipped + result.tools.len());
            break;
        }
        if python {
            if result.python.is_empty() {
                result.python.push_str(PYTHON_HEADER);
            }
            result.python.push_str(&tool.declaration);
        }
        result.tools.push(Match {
            server,
            server_label: bounded_label(server, 96),
            name: if access.call.is_some() {
                &tool.wire.name
            } else {
                tool.alias()
            },
            description,
            revision: access.revision,
            python_name: access.call.and(access.revision).map(|_| tool.alias()),
            call: match (view, access.call) {
                (View::Code, Some(DirectCall::Local)) => Some(DirectCall::Unavailable),
                (_, call) => call,
            },
            input_schema,
            input_schema_partial,
        });
    }
    result
}

fn fits_input_hint(value: &Value) -> bool {
    value.to_string().len() <= MAX_INPUT_SCHEMA_HINT_BYTES
}

fn input_hint(schema: &Value) -> Value {
    let mut hint = json!({"type":"object", "required":[], "properties":{}});
    let required = schema["required"].as_array();
    if let Some(keys) = required {
        let names = keys.iter().filter_map(Value::as_str).take(MAX_HINT_FIELDS);
        for key in names {
            if let Some(keys) = hint["required"].as_array_mut() {
                keys.push(json!(key));
            }
            if !fits_input_hint(&hint) {
                if let Some(keys) = hint["required"].as_array_mut() {
                    keys.pop();
                }
                break;
            }
        }
    }
    let Some(properties) = schema["properties"].as_object() else {
        return hint;
    };
    let required = required.into_iter().flatten().filter_map(Value::as_str);
    let fields = required
        .chain(properties.keys().map(String::as_str))
        .take(MAX_HINT_FIELDS);
    for key in fields {
        let Some(property) = properties.get(key) else {
            continue;
        };
        if hint["properties"].get(key).is_some() {
            continue;
        }
        hint["properties"][key] = json!({});
        if !fits_input_hint(&hint) {
            if let Some(fields) = hint["properties"].as_object_mut() {
                fields.remove(key);
            }
            continue;
        }
        for constraint in [
            "type",
            "enum",
            "const",
            "default",
            "minimum",
            "maximum",
            "exclusiveMinimum",
            "exclusiveMaximum",
            "multipleOf",
            "minLength",
            "maxLength",
            "pattern",
            "format",
            "minItems",
            "maxItems",
            "uniqueItems",
            "items",
            "required",
            "properties",
            "additionalProperties",
        ] {
            let mut schemas =
                std::iter::successors(Some(property), |field| local_reference(field, schema))
                    .take(MAX_TYPE_DEPTH);
            if let Some(value) = schemas.find_map(|field| field.get(constraint))
                && fits_input_hint(value)
            {
                hint["properties"][key][constraint] = value.clone();
                if !fits_input_hint(&hint)
                    && let Some(field) = hint["properties"][key].as_object_mut()
                {
                    field.remove(constraint);
                }
            }
        }
    }
    hint
}

fn local_reference<'a>(schema: &Value, root: &'a Value) -> Option<&'a Value> {
    let pointer = schema["$ref"].as_str()?.strip_prefix('#')?;
    if !pointer.starts_with('/') {
        return None;
    }
    root.pointer(pointer)
}

fn bounded_label(text: &str, limit: usize) -> String {
    text.chars()
        .take(limit)
        .map(|ch| if ch.is_control() { ' ' } else { ch })
        .collect()
}

fn declaration(name: &str, tool: &WireTool) -> String {
    let mut types = PythonTypes {
        prefix: format!("Mcp_{name}"),
        definitions: String::new(),
        remaining: MAX_TYPE_NODES,
        allow_open_objects: false,
    };
    let args = types.schema_type(&tool.input_schema, &tool.input_schema, 0);
    types.allow_open_objects = true;
    let data = tool.output_schema.as_ref().map_or_else(
        || "JsonValue".to_owned(),
        |schema| types.schema_type(schema, schema, 0),
    );
    let result = result_declaration(name, &args, &data, &types.definitions);
    if result.len() > MAX_DECLARATION_BYTES {
        result_declaration(name, "dict[str, JsonValue]", "JsonValue", "")
    } else {
        result
    }
}

fn result_declaration(name: &str, args: &str, data: &str, definitions: &str) -> String {
    let result = format!("Mcp_{name}_Result");
    format!(
        "\n{definitions}{result} = TypedDict(\"{result}\", {{\"data\": NotRequired[{data}], \
        \"blocks\": list[McpBlock]}})\ndef {name}(args: {args}, /) -> {result}: ...\n"
    )
}

struct PythonTypes {
    prefix: String,
    definitions: String,
    remaining: usize,
    allow_open_objects: bool,
}

impl PythonTypes {
    fn schema_type(&mut self, schema: &Value, root: &Value, depth: usize) -> String {
        if depth == MAX_TYPE_DEPTH || self.remaining == 0 {
            return "JsonValue".to_owned();
        }
        self.remaining -= 1;
        if schema["$ref"].is_string() {
            return local_reference(schema, root).map_or_else(
                || "JsonValue".to_owned(),
                |target| self.schema_type(target, root, depth + 1),
            );
        }
        match &schema["type"] {
            Value::String(kind) => self.kind(kind, schema, root, depth),
            Value::Array(kinds) if (2..=4).contains(&kinds.len()) => {
                let kinds = kinds
                    .iter()
                    .map(|kind| self.kind(kind.as_str().unwrap_or_default(), schema, root, depth));
                let types: Vec<String> = kinds.collect();
                types.join(" | ")
            }
            _ => "JsonValue".to_owned(),
        }
    }

    fn kind(&mut self, kind: &str, schema: &Value, root: &Value, depth: usize) -> String {
        let primitive = match kind {
            "null" => "None",
            "boolean" => "bool",
            "integer" => "int",
            "number" => "float | int",
            "string" => "str",
            "array" => {
                return format!(
                    "list[{}]",
                    self.schema_type(&schema["items"], root, depth + 1)
                );
            }
            "object" => return self.object_type(schema, root, depth),
            _ => "JsonValue",
        };
        primitive.to_owned()
    }

    fn object_type(&mut self, schema: &Value, root: &Value, depth: usize) -> String {
        if !self.allow_open_objects
            && (schema["additionalProperties"] != false
                || schema.get("patternProperties").is_some_and(|patterns| {
                    patterns
                        .as_object()
                        .is_none_or(|entries| !entries.is_empty())
                }))
        {
            return "dict[str, JsonValue]".to_owned();
        }
        let Some(properties) = schema["properties"].as_object() else {
            return "dict[str, JsonValue]".to_owned();
        };
        if properties.len() > self.remaining || properties.keys().any(|key| key.len() > 128) {
            return "dict[str, JsonValue]".to_owned();
        }
        let required = schema["required"].as_array();
        let mut fields = String::new();
        for (key, field) in properties {
            let field_type = self.schema_type(field, root, depth + 1);
            let quoted_key = Value::String(key.clone());
            if required.is_some_and(|keys| keys.iter().any(|entry| entry == key)) {
                let _ = write!(fields, "{quoted_key}: {field_type}, ");
            } else {
                let _ = write!(fields, "{quoted_key}: NotRequired[{field_type}], ");
            }
        }
        let alias = format!(
            "{}_Type{}",
            self.prefix,
            self.definitions.lines().count() + 1
        );
        let _ = writeln!(
            self.definitions,
            "{alias} = TypedDict(\"{alias}\", {{{fields}}})"
        );
        alias
    }
}
