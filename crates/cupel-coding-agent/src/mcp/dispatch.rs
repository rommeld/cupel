use serde_json::{Map, Value, json};

use cupel_core::types::ImageContent;

use crate::mcp::artifacts::decode_data;
use crate::mcp::http::WireTool;
use crate::mcp::worker::RunError;
use crate::tools::read::image_mime_type_from_bytes;

const MAX_ARGUMENT_BYTES: usize = 16 * 1024;
const MAX_SCHEMA_BYTES: usize = 32 * 1024;
const MAX_BLOCKS: usize = 128;
const MAX_INLINE_TEXT_BYTES: usize = 1024;
const INLINE_TEXT_BUDGET: usize = 4 * 1024;
const MAX_SELECTED_TEXT_BYTES: usize = 16 * 1024;

pub(super) struct WireValidators {
    input: jsonschema::Validator,
    output: Option<jsonschema::Validator>,
}

impl WireValidators {
    pub(super) fn new(tool: &WireTool) -> Result<Self, RunError> {
        Ok(Self {
            input: validator(&tool.input_schema)?,
            output: tool.output_schema.as_ref().map(validator).transpose()?,
        })
    }

    pub(super) fn arguments(&self, args: &Value) -> Result<(), RunError> {
        if args.to_string().len() > MAX_ARGUMENT_BYTES || !self.input.is_valid(args) {
            return Err(RunError::InputSchema);
        }
        Ok(())
    }

    pub(super) fn output(&self, result: &Value) -> Result<(), RunError> {
        if let Some(schema) = &self.output
            && !result
                .get("structuredContent")
                .is_some_and(|value| schema.is_valid(value))
        {
            return Err(RunError::OutputSchema);
        }
        Ok(())
    }
}

pub(super) fn validator(schema: &Value) -> Result<jsonschema::Validator, RunError> {
    let mut nodes = 512;
    if schema.to_string().len() > MAX_SCHEMA_BYTES || !supported_schema(schema, 0, &mut nodes) {
        return Err(RunError::Schema);
    }
    let Ok(validator) = jsonschema::validator_for(schema) else {
        return Err(RunError::Schema);
    };
    Ok(validator)
}

fn supported_schema(value: &Value, depth: usize, budget: &mut usize) -> bool {
    if depth >= 24 || *budget == 0 {
        return false;
    }
    *budget -= 1;
    match value {
        Value::Object(entries) => entries.iter().all(|(name, value)| match name.as_str() {
            "$ref" => value
                .as_str()
                .is_some_and(|reference| reference.starts_with("#/")),
            "$dynamicRef" | "$recursiveRef" | "x-mcp-header" => false,
            _ => supported_schema(value, depth + 1, budget),
        }),
        Value::Array(items) => items
            .iter()
            .all(|item| supported_schema(item, depth + 1, budget)),
        _ => true,
    }
}

pub(super) struct RunBlocks {
    key: String,
    blocks: Vec<Value>,
    remaining_text: usize,
}

impl RunBlocks {
    pub(super) fn new() -> Result<Self, RunError> {
        let Ok(key) = getrandom::u64() else {
            return Err(RunError::JsonValue);
        };
        Ok(Self {
            key: format!("{key:016x}"),
            blocks: Vec::new(),
            remaining_text: INLINE_TEXT_BUDGET,
        })
    }

    pub(super) fn project(&mut self, mut result: Value) -> Result<Value, RunError> {
        let content = result.get_mut("content").ok_or(RunError::MalformedResult)?;
        let Value::Array(content) = content.take() else {
            return Err(RunError::MalformedResult);
        };
        if content.len() > MAX_BLOCKS - self.blocks.len() {
            return Err(RunError::ResultLimit);
        }
        let mut descriptors = Vec::with_capacity(content.len());
        for block in content {
            let kind = block["type"].as_str().ok_or(RunError::MalformedResult)?;
            if !matches!(
                kind,
                "text" | "image" | "audio" | "resource" | "resource_link"
            ) {
                return Err(RunError::MalformedResult);
            }
            let handle = format!("{}:{}", self.key, self.blocks.len());
            let mut descriptor = json!({"type": kind, "handle": handle});
            if kind == "text" {
                let text = block["text"].as_str().ok_or(RunError::MalformedResult)?;
                if text.len() <= MAX_INLINE_TEXT_BYTES.min(self.remaining_text) {
                    self.remaining_text -= text.len();
                    descriptor["text"] = json!(text);
                }
            }
            descriptors.push(descriptor);
            self.blocks.push(block);
        }

        let mut projected = Map::new();
        if let Some(data) = result.get_mut("structuredContent") {
            projected.insert("data".to_owned(), data.take());
        }
        projected.insert("blocks".to_owned(), Value::Array(descriptors));
        Ok(Value::Object(projected))
    }

    pub(super) fn select(mut self, value: Value) -> Result<Selection, RunError> {
        if let Some(object) = value.as_object()
            && object.len() == 1
            && let Some(handle) = object.get("$block")
        {
            let index = handle
                .as_str()
                .and_then(|handle| handle.split_once(':'))
                .filter(|(key, _)| *key == self.key)
                .and_then(|(_, index)| index.parse::<usize>().ok())
                .ok_or(RunError::Denied)?;
            let mut block = self.blocks.get_mut(index).ok_or(RunError::Denied)?.take();
            if block["type"] == "text" {
                let text = block["text"].as_str().ok_or(RunError::MalformedResult)?;
                if text.len() > MAX_SELECTED_TEXT_BYTES {
                    return Err(RunError::ResultLimit);
                }
                return Ok(Selection::Text(text.to_owned()));
            }
            if block["type"] == "image" {
                return take_image(&mut block).map(Selection::Image);
            }
            return Ok(Selection::Artifact(block));
        }
        Ok(Selection::Text(value.to_string()))
    }
}

/// Move verified image data into a native model input, leaving its metadata in the MCP block.
pub(super) fn take_image(block: &mut Value) -> Result<ImageContent, RunError> {
    let bytes = decode_data(block)?;
    let mime_type = image_mime_type_from_bytes(&bytes).ok_or(RunError::MalformedResult)?;
    if block["mimeType"] != mime_type {
        return Err(RunError::MalformedResult);
    }
    let Some(Value::String(data)) = block.as_object_mut().and_then(|block| block.remove("data"))
    else {
        return Err(RunError::MalformedResult);
    };
    Ok(ImageContent {
        data,
        mime_type: mime_type.to_owned(),
    })
}

pub(super) enum Selection {
    Text(String),
    Image(ImageContent),
    Artifact(Value),
}
