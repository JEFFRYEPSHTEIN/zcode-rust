//! Structured formatting of user chat attachments (text, source code, and images)
//! for `agent_bridge` without inflating `agent_bridge.rs` past the 128 KB limit.

use serde_json::Value;
use zcode_llm::ContentPart;

const MAX_TOTAL_TEXT_ATTACHMENT_CHARS: usize = 120_000;

fn language_tag_for_name(name: &str) -> &'static str {
    let ext = name
        .rsplit('.')
        .next()
        .map(str::to_ascii_lowercase)
        .unwrap_or_default();
    match ext.as_str() {
        "rs" => "rust",
        "ts" | "tsx" | "mts" | "cts" => "typescript",
        "js" | "jsx" | "mjs" | "cjs" => "javascript",
        "py" | "pyw" | "pyi" => "python",
        "json" | "jsonc" | "jsonl" => "json",
        "md" | "mdx" => "markdown",
        "toml" => "toml",
        "yaml" | "yml" => "yaml",
        "html" | "htm" => "html",
        "css" | "scss" | "sass" | "less" => "css",
        "sh" | "bash" | "zsh" => "bash",
        "ps1" | "psm1" => "powershell",
        "bat" | "cmd" => "bat",
        "sql" => "sql",
        "xml" => "xml",
        "go" => "go",
        "c" | "h" => "c",
        "cpp" | "cc" | "cxx" | "hpp" => "cpp",
        "cs" => "csharp",
        "java" => "java",
        "kt" | "kts" => "kotlin",
        _ => "",
    }
}

pub fn parse_data_url_image(data_url: &str) -> Option<(String, String)> {
    let rest = data_url.strip_prefix("data:")?;
    let (meta, b64) = rest.split_once(";base64,")?;
    let mime = meta.trim().to_ascii_lowercase();
    if !mime.starts_with("image/") || b64.trim().is_empty() {
        return None;
    }
    Some((mime, b64.trim().to_string()))
}

/// Formats inline text/code attachments into `<attachment ...>` blocks (with total char cap)
/// and extracts any base64 image attachments as `ContentPart::ImageBase64`.
pub fn format_attachments_for_prompt(
    base_text: &str,
    attachments_val: Option<&Value>,
) -> (String, Vec<ContentPart>) {
    let Some(items) = attachments_val.and_then(Value::as_array) else {
        return (base_text.to_string(), Vec::new());
    };
    if items.is_empty() {
        return (base_text.to_string(), Vec::new());
    }

    let mut text_blocks = Vec::new();
    let mut image_parts = Vec::new();
    let mut remaining_chars = MAX_TOTAL_TEXT_ATTACHMENT_CHARS;

    for item in items {
        let kind = item.get("kind").and_then(Value::as_str).unwrap_or("");
        let name = item
            .get("name")
            .or_else(|| item.get("fileName"))
            .or_else(|| item.get("filename"))
            .and_then(Value::as_str)
            .unwrap_or("attachment");
        let mime = item
            .get("mimeType")
            .or_else(|| item.get("mime"))
            .and_then(Value::as_str)
            .unwrap_or("text/plain");

        if kind == "image" || mime.starts_with("image/") {
            if let Some(data_url) = item.get("dataUrl").and_then(Value::as_str)
                && let Some((media_type, data)) = parse_data_url_image(data_url)
            {
                image_parts.push(ContentPart::ImageBase64 { media_type, data });
                continue;
            }
            if let Some(b64) = item.get("dataBase64").and_then(Value::as_str)
                && !b64.trim().is_empty()
            {
                image_parts.push(ContentPart::ImageBase64 {
                    media_type: mime.to_string(),
                    data: b64.trim().to_string(),
                });
                continue;
            }
        }

        if let Some(content) = item
            .get("content")
            .or_else(|| item.get("textContent"))
            .and_then(Value::as_str)
        {
            let lang = language_tag_for_name(name);
            let body = if content.chars().count() > remaining_chars {
                let kept: String = content.chars().take(remaining_chars).collect();
                let omitted = content.chars().count().saturating_sub(remaining_chars);
                remaining_chars = 0;
                format!("{kept}\n[... truncated {omitted} chars ...]")
            } else {
                remaining_chars = remaining_chars.saturating_sub(content.chars().count());
                content.to_string()
            };
            text_blocks.push(format!(
                "<attachment name=\"{name}\" mime=\"{mime}\">\n```{lang}\n{body}\n```\n</attachment>"
            ));
        }
    }

    if text_blocks.is_empty() {
        return (base_text.to_string(), image_parts);
    }
    let combined = if base_text.trim().is_empty() {
        text_blocks.join("\n\n")
    } else {
        format!("{}\n\n{}", base_text.trim(), text_blocks.join("\n\n"))
    };
    (combined, image_parts)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn formats_text_and_extracts_image_parts() {
        let arr = json!([
            {
                "kind": "text",
                "name": "config.json",
                "mimeType": "application/json",
                "content": "{\"ok\":true}"
            },
            {
                "kind": "image",
                "name": "screen.png",
                "mimeType": "image/png",
                "dataUrl": "data:image/png;base64,iVBORw0KGgo="
            }
        ]);
        let (prompt, parts) = format_attachments_for_prompt("Inspect this", Some(&arr));
        assert!(prompt.contains("<attachment name=\"config.json\" mime=\"application/json\">"));
        assert!(prompt.contains("```json"));
        assert_eq!(parts.len(), 1);
    }
}
